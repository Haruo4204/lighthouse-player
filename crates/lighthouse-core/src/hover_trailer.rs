//! Hover trailers: source policy + dwell/play state machine (pure core logic).
//!
//! INTEGRATION HANDOFF (not yet registered in `lib.rs` — deliberately, while
//! other divisions have the tree dirty):
//!   1. Add `pub mod hover_trailer;` to `crates/lighthouse-core/src/lib.rs`.
//!   2. The GPUI adapter owns all timers/threads/network. It feeds this
//!      machine monotonic millisecond timestamps via [`HoverTrailer::handle`]
//!      (or the `on_*` methods), schedules a wake-up at
//!      [`HoverTrailer::next_deadline_ms`], and executes the returned
//!      [`HoverEffect`]s. No timers, threads, or I/O live in here.
//!   3. On `ResolveTrailer`, the adapter looks up trailer candidates from
//!      official/licensed metadata only (e.g. a provider record flagged
//!      official, site=YouTube, type=Trailer) and reports back exactly one
//!      [`ResolveOutcome`] carrying the generation it was given. Stale
//!      generations are ignored by the machine, so the adapter never has to
//!      race-check on its own.
//!   4. On `StartMuted`, play muted, inline in the preview card, no controls
//!      chrome. For [`TrailerKind::YouTubeEmbed`] the URL is an official
//!      youtube-nocookie embed URL: load it in the official embed player.
//!      NEVER extract a stream from YouTube (no yt-dlp or similar); stream
//!      hosts such as `*.googlevideo.com` are rejected by policy below.
//!   5. `Stop` and `ShowArtwork` both mean "tear the player down now";
//!      `ShowArtwork` additionally says the card stays up showing artwork.
//!
//! Policy summary (conservative by design — when in doubt, artwork):
//!   * https only; no credentials, no non-standard ports, no IP-literal or
//!     private/local hosts, no torrents/info-hashes, no unknown hosts.
//!   * Direct files (.mp4/.webm only) only from allowlisted official CDN
//!     domains (Apple trailer/artwork CDNs) or archive.org.
//!   * YouTube only as an official embed of a bare 11-char video id.
//!   * Host allowlisting is necessary but not sufficient: the adapter must
//!     also attest provenance ([`SourceProvenance`]). A YouTube id or an
//!     Apple CDN path says nothing about who uploaded/owns the trailer, so
//!     `Unknown` provenance is always rejected, and archive.org is accepted
//!     only for material the adapter has verified is public domain.
//!
//! Behaviour summary:
//!   * Hover starts a dwell: preview opens after ~400 ms, the trailer only
//!     starts resolving after a further ~600 ms of continued hover, so a
//!     pointer sweeping across a row never fires network or playback.
//!   * One trailer at a time. Entering a new title cancels/stops the old
//!     one; a generation counter makes late resolve results harmless.
//!   * Leave, scroll, settings-off, reduced-motion, or data-saver stop
//!     playback instantly (same call, no fade-out state).
//!   * No trailer / resolve failure / rejected source / playback failure
//!     all fall back to artwork, with a per-title cooldown so a broken or
//!     trailer-less title is not re-resolved on every hover.

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

/// User/platform settings gating hover trailers.
///
/// Default decision: `enabled` defaults to ON. A hover is explicit intent,
/// playback is muted, and the dwell gates plus instant stop keep it from
/// being surprising; the user can turn it off in settings. Reduced-motion
/// and data-saver are platform signals and force trailers off regardless of
/// the user toggle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoverTrailerSettings {
    /// User toggle ("play trailers on hover"). Default: true.
    pub enabled: bool,
    /// Platform reduced-motion preference. Forces trailers off.
    pub reduced_motion: bool,
    /// Platform/app data-saver mode. Forces trailers off.
    pub data_saver: bool,
    /// Hover time before the preview card opens. Default 400 ms.
    pub preview_delay_ms: u64,
    /// Additional hover time after the preview opens before a trailer
    /// starts resolving. Default 600 ms (so ~1000 ms total from hover).
    pub trailer_dwell_ms: u64,
    /// Per-title cooldown after a resolve/playback failure or a rejected
    /// source, during which re-hovering shows artwork without retrying.
    /// Default 5 minutes.
    pub failure_cooldown_ms: u64,
    /// Per-title cooldown after the provider says "no trailer exists".
    /// Longer than the failure cooldown: absence changes rarely.
    /// Default 30 minutes.
    pub no_trailer_cooldown_ms: u64,
}

impl Default for HoverTrailerSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            reduced_motion: false,
            data_saver: false,
            preview_delay_ms: 400,
            trailer_dwell_ms: 600,
            failure_cooldown_ms: 5 * 60 * 1_000,
            no_trailer_cooldown_ms: 30 * 60 * 1_000,
        }
    }
}

/// Why trailers are currently forced off, for settings/UI copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisabledReason {
    UserOff,
    ReducedMotion,
    DataSaver,
}

impl HoverTrailerSettings {
    /// True only when the user toggle is on AND no platform signal forces
    /// trailers off.
    pub fn effective_enabled(&self) -> bool {
        self.disabled_reason().is_none()
    }

    pub fn disabled_reason(&self) -> Option<DisabledReason> {
        if !self.enabled {
            Some(DisabledReason::UserOff)
        } else if self.reduced_motion {
            Some(DisabledReason::ReducedMotion)
        } else if self.data_saver {
            Some(DisabledReason::DataSaver)
        } else {
            None
        }
    }

    // Clamps guard against absurd persisted values making hover feel broken
    // (a 60 s dwell) or turning cooldowns into permanent bans.
    fn preview_delay(&self) -> u64 {
        self.preview_delay_ms.min(5_000)
    }
    fn trailer_dwell(&self) -> u64 {
        self.trailer_dwell_ms.min(5_000)
    }
    fn failure_cooldown(&self) -> u64 {
        self.failure_cooldown_ms.min(24 * 60 * 60 * 1_000)
    }
    fn no_trailer_cooldown(&self) -> u64 {
        self.no_trailer_cooldown_ms.min(7 * 24 * 60 * 60 * 1_000)
    }
}

// ---------------------------------------------------------------------------
// Trailer source policy
// ---------------------------------------------------------------------------

/// What the adapter asserts about where a candidate came from. The URL
/// alone can never prove a trailer is official, so this attestation is
/// required and cross-checked against the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceProvenance {
    /// Official/licensed metadata marked this trailer official
    /// (e.g. provider record: type=Trailer, official=true).
    OfficialProviderMetadata,
    /// Adapter verified the material is public domain (archive.org only).
    PublicDomain,
    /// Scraped, user-supplied, or otherwise unattested. Always rejected.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrailerContainer {
    Mp4,
    WebM,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrailerKind {
    /// Direct media file from an allowlisted official CDN / archive.org.
    Direct(TrailerContainer),
    /// Official YouTube embed player (never an extracted stream).
    YouTubeEmbed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RejectReason {
    /// Not a parseable absolute URL (or absurdly long / contains controls).
    MalformedUrl,
    /// Scheme is not https (http, file, data, blob, rtsp, ...).
    NotHttps,
    /// `user:pass@host` style authority.
    CredentialsPresent,
    /// Explicit port other than 443.
    NonStandardPort,
    /// Loopback/private/link-local IP, localhost, *.local, *.internal, ...
    PrivateOrLocalHost,
    /// Public IP-literal host: no hostname means no allowlist match.
    IpLiteralHost,
    /// magnet:, .torrent, infoHash/btih parameters.
    TorrentOrInfoHash,
    /// Extracted-stream host (e.g. *.googlevideo.com). Embed, don't extract.
    StreamExtractionNotAllowed,
    /// Host is not on the official allowlist (generic CDNs included: a
    /// shared CDN hostname proves nothing about the tenant).
    UnknownHost,
    /// Direct file that is not .mp4/.webm.
    UnsupportedContainer,
    /// YouTube URL without a well-formed 11-character video id.
    InvalidYouTubeId,
    /// Provenance was `Unknown`.
    ProvenanceNotOfficial,
    /// Provenance does not match the host class (e.g. archive.org without
    /// a public-domain attestation).
    ProvenanceMismatch,
}

/// Result of classifying one candidate trailer URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrailerClassification {
    /// Direct .mp4/.webm on an allowlisted official host.
    OfficialDirect {
        url: String,
        host: String,
        container: TrailerContainer,
    },
    /// Official YouTube embed. `embed_url` is built by us from the bare id
    /// (muted autoplay, no controls); the adapter must not substitute a
    /// stream URL for it.
    OfficialYouTubeId {
        id: String,
        embed_url: String,
    },
    Rejected(RejectReason),
}

impl TrailerClassification {
    pub fn is_official(&self) -> bool {
        !matches!(self, TrailerClassification::Rejected(_))
    }

    /// The URL the adapter should hand to the player, if accepted.
    pub fn playable_url(&self) -> Option<&str> {
        match self {
            TrailerClassification::OfficialDirect { url, .. } => Some(url),
            TrailerClassification::OfficialYouTubeId { embed_url, .. } => Some(embed_url),
            TrailerClassification::Rejected(_) => None,
        }
    }

    pub fn kind(&self) -> Option<TrailerKind> {
        match self {
            TrailerClassification::OfficialDirect { container, .. } => {
                Some(TrailerKind::Direct(*container))
            }
            TrailerClassification::OfficialYouTubeId { .. } => Some(TrailerKind::YouTubeEmbed),
            TrailerClassification::Rejected(_) => None,
        }
    }
}

/// Direct-file host allowlist (exact domain or any subdomain of it).
/// Deliberately tiny. Adding a domain here is a policy decision: it must be
/// operated by the rights holder / official distributor for trailers.
const DIRECT_HOST_ALLOWLIST: &[&str] = &[
    // Apple trailer + artwork CDNs (trailers.apple.com, *.mzstatic.com).
    "apple.com",
    "mzstatic.com",
];

/// archive.org is handled separately: public-domain attestation required,
/// and only the /download/ file path is accepted.
const ARCHIVE_HOST: &str = "archive.org";

const YOUTUBE_HOSTS: &[&str] = &[
    "youtube.com",
    "www.youtube.com",
    "m.youtube.com",
    "youtube-nocookie.com",
    "www.youtube-nocookie.com",
];
const YOUTUBE_SHORT_HOST: &str = "youtu.be";

const MAX_URL_LEN: usize = 2_048;

struct ParsedUrl<'a> {
    scheme: String, // lowercased
    host: String,   // lowercased, brackets stripped for IPv6
    is_ipv6_literal: bool,
    port: Option<u16>,
    path: &'a str,
    query: Option<&'a str>,
}

fn parse_url(url: &str) -> Result<ParsedUrl<'_>, RejectReason> {
    if url.is_empty() || url.len() > MAX_URL_LEN {
        return Err(RejectReason::MalformedUrl);
    }
    // No whitespace, controls, or backslashes anywhere: all are classic
    // parser-differential tricks, and legitimate trailer URLs need none.
    if url
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return Err(RejectReason::MalformedUrl);
    }
    let (scheme, rest) = url.split_once("://").ok_or(RejectReason::MalformedUrl)?;
    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return Err(RejectReason::MalformedUrl);
    }
    // Authority ends at the first '/', '?' or '#'.
    let authority_end = rest
        .find(|c| c == '/' || c == '?' || c == '#')
        .unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let tail = &rest[authority_end..];
    if authority.contains('@') {
        return Err(RejectReason::CredentialsPresent);
    }
    // Empty authority is left for the caller: `file:///x` should report
    // NotHttps, while `https:///x` is malformed.

    let (host_raw, port, is_ipv6_literal) = if let Some(stripped) = authority.strip_prefix('[') {
        // [ipv6] or [ipv6]:port
        let (inside, after) = stripped.split_once(']').ok_or(RejectReason::MalformedUrl)?;
        let port = match after {
            "" => None,
            _ => Some(parse_port(
                after.strip_prefix(':').ok_or(RejectReason::MalformedUrl)?,
            )?),
        };
        (inside, port, true)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port_str)) => (host, Some(parse_port(port_str)?), false),
            None => (authority, None, false),
        }
    };
    if host_raw.contains('%') {
        return Err(RejectReason::MalformedUrl);
    }
    let host = host_raw.trim_end_matches('.').to_ascii_lowercase();

    // Split tail into path / query (fragment is never sent to a server and
    // is ignored for classification).
    let tail_no_fragment = tail.split('#').next().unwrap_or("");
    let (path, query) = match tail_no_fragment.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (tail_no_fragment, None),
    };

    Ok(ParsedUrl {
        scheme: scheme.to_ascii_lowercase(),
        host,
        is_ipv6_literal,
        port,
        path,
        query,
    })
}

fn parse_port(s: &str) -> Result<u16, RejectReason> {
    if s.is_empty() || !s.chars().all(|c| c.is_ascii_digit()) {
        return Err(RejectReason::MalformedUrl);
    }
    s.parse::<u16>().map_err(|_| RejectReason::MalformedUrl)
}

fn host_matches_domain(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn is_private_or_local_host(host: &str, is_ipv6_literal: bool) -> Option<RejectReason> {
    if host == "localhost"
        || [".local", ".internal", ".home", ".lan", ".corp", ".intranet"]
            .iter()
            .any(|suffix| host.ends_with(suffix))
    {
        return Some(RejectReason::PrivateOrLocalHost);
    }
    if is_ipv6_literal {
        return Some(match host.parse::<Ipv6Addr>() {
            Ok(ip) => {
                let seg0 = ip.segments()[0];
                if ip.is_loopback()
                    || ip.is_unspecified()
                    || ip.is_multicast()
                    || (seg0 & 0xfe00) == 0xfc00 // unique-local fc00::/7
                    || (seg0 & 0xffc0) == 0xfe80
                // link-local fe80::/10
                {
                    RejectReason::PrivateOrLocalHost
                } else {
                    RejectReason::IpLiteralHost
                }
            }
            Err(_) => RejectReason::MalformedUrl,
        });
    }
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        let [a, b, _, _] = ip.octets();
        let private = ip.is_private()
            || ip.is_loopback()
            || ip.is_link_local()
            || ip.is_unspecified()
            || ip.is_multicast()
            || ip.is_broadcast()
            || ip.is_documentation()
            || (a == 100 && (64..=127).contains(&b)) // CGNAT 100.64.0.0/10
            || a == 0;
        return Some(if private {
            RejectReason::PrivateOrLocalHost
        } else {
            RejectReason::IpLiteralHost
        });
    }
    None
}

fn looks_like_torrent(url: &str, parsed: &ParsedUrl<'_>) -> bool {
    let lower_url = url.to_ascii_lowercase();
    if lower_url.starts_with("magnet:") || parsed.scheme == "magnet" {
        return true;
    }
    let path_lower = parsed.path.to_ascii_lowercase();
    if path_lower.ends_with(".torrent") || path_lower.contains(".torrent/") {
        return true;
    }
    if let Some(query) = parsed.query {
        let q = query.to_ascii_lowercase();
        if q.contains("btih") || q.contains("infohash") || q.contains("info_hash") {
            return true;
        }
    }
    false
}

fn valid_youtube_id(id: &str) -> bool {
    id.len() == 11
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn youtube_id_from(parsed: &ParsedUrl<'_>) -> Option<String> {
    let segments: Vec<&str> = parsed.path.split('/').filter(|s| !s.is_empty()).collect();
    let candidate: Option<&str> = if parsed.host == YOUTUBE_SHORT_HOST {
        if segments.len() == 1 {
            Some(segments[0])
        } else {
            None
        }
    } else {
        match segments.as_slice() {
            ["watch"] => parsed.query.and_then(|q| {
                q.split('&').find_map(|pair| {
                    let (k, v) = pair.split_once('=')?;
                    if k == "v" {
                        Some(v)
                    } else {
                        None
                    }
                })
            }),
            ["embed", id] | ["shorts", id] => Some(id),
            _ => None,
        }
    };
    candidate
        .filter(|id| valid_youtube_id(id))
        .map(|id| id.to_string())
}

fn youtube_embed_url(id: &str) -> String {
    format!(
        "https://www.youtube-nocookie.com/embed/{id}?autoplay=1&mute=1&controls=0&rel=0&playsinline=1"
    )
}

/// Classify one candidate trailer URL against the official/legal policy.
///
/// `provenance` is the adapter's attestation; see [`SourceProvenance`].
/// Anything not clearly official is rejected and the card shows artwork.
pub fn classify_trailer_url(raw_url: &str, provenance: SourceProvenance) -> TrailerClassification {
    use TrailerClassification::Rejected;

    let url = raw_url.trim();
    // magnet: has no "//" authority, so catch it before URL parsing.
    if url.to_ascii_lowercase().starts_with("magnet:") {
        return Rejected(RejectReason::TorrentOrInfoHash);
    }
    let parsed = match parse_url(url) {
        Ok(p) => p,
        Err(reason) => return Rejected(reason),
    };
    if looks_like_torrent(url, &parsed) {
        return Rejected(RejectReason::TorrentOrInfoHash);
    }
    if parsed.scheme != "https" {
        return Rejected(RejectReason::NotHttps);
    }
    if parsed.host.is_empty() {
        return Rejected(RejectReason::MalformedUrl);
    }
    if let Some(port) = parsed.port {
        if port != 443 {
            return Rejected(RejectReason::NonStandardPort);
        }
    }
    if let Some(reason) = is_private_or_local_host(&parsed.host, parsed.is_ipv6_literal) {
        return Rejected(reason);
    }
    // Hostname sanity: dotted, label-safe. (Allowlist matching below would
    // reject these anyway; this just keeps reasons honest.)
    if !parsed.host.contains('.')
        || parsed.host.starts_with('.')
        || parsed.host.contains("..")
        || !parsed
            .host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
    {
        return Rejected(RejectReason::UnknownHost);
    }
    if provenance == SourceProvenance::Unknown {
        return Rejected(RejectReason::ProvenanceNotOfficial);
    }

    // Extracted YouTube streams: never allowed, embed instead.
    if host_matches_domain(&parsed.host, "googlevideo.com") {
        return Rejected(RejectReason::StreamExtractionNotAllowed);
    }

    // Official YouTube embed.
    if YOUTUBE_HOSTS.contains(&parsed.host.as_str()) || parsed.host == YOUTUBE_SHORT_HOST {
        if provenance != SourceProvenance::OfficialProviderMetadata {
            return Rejected(RejectReason::ProvenanceMismatch);
        }
        return match youtube_id_from(&parsed) {
            Some(id) => TrailerClassification::OfficialYouTubeId {
                embed_url: youtube_embed_url(&id),
                id,
            },
            None => Rejected(RejectReason::InvalidYouTubeId),
        };
    }

    // archive.org: public-domain attestation + /download/ path only.
    if host_matches_domain(&parsed.host, ARCHIVE_HOST) {
        if provenance != SourceProvenance::PublicDomain {
            return Rejected(RejectReason::ProvenanceMismatch);
        }
        if !parsed.path.starts_with("/download/") {
            return Rejected(RejectReason::UnknownHost);
        }
        return classify_direct(url, &parsed);
    }

    // Allowlisted official direct-file CDNs.
    if DIRECT_HOST_ALLOWLIST
        .iter()
        .any(|domain| host_matches_domain(&parsed.host, domain))
    {
        if provenance != SourceProvenance::OfficialProviderMetadata {
            return Rejected(RejectReason::ProvenanceMismatch);
        }
        return classify_direct(url, &parsed);
    }

    Rejected(RejectReason::UnknownHost)
}

fn classify_direct(url: &str, parsed: &ParsedUrl<'_>) -> TrailerClassification {
    let path_lower = parsed.path.to_ascii_lowercase();
    let container = if path_lower.ends_with(".mp4") {
        TrailerContainer::Mp4
    } else if path_lower.ends_with(".webm") {
        TrailerContainer::WebM
    } else {
        return TrailerClassification::Rejected(RejectReason::UnsupportedContainer);
    };
    TrailerClassification::OfficialDirect {
        url: url.to_string(),
        host: parsed.host.clone(),
        container,
    }
}

// ---------------------------------------------------------------------------
// State machine
// ---------------------------------------------------------------------------

/// Why a card is showing artwork instead of a trailer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtworkReason {
    /// Trailers off (user toggle / reduced motion / data saver).
    Disabled,
    /// Title is in failure/no-trailer cooldown until this timestamp.
    Cooldown { until_ms: u64 },
    /// Provider has no trailer for this title.
    NoTrailer,
    /// Resolve attempt failed (network/provider error).
    ResolveFailed,
    /// Candidate URL failed the source policy.
    RejectedSource(RejectReason),
    /// Playback started then failed.
    PlaybackFailed,
    /// Trailer played to the end; no auto-restart (adapter may loop the
    /// player internally if it wants, core will not re-resolve).
    Ended,
}

/// Observable state of the (single) hover session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoverState {
    Idle,
    /// Pointer is on the card; counting towards preview-open, then towards
    /// trailer-resolve. `preview_open` flips at the preview deadline.
    Dwelling {
        title_id: String,
        generation: u64,
        preview_open: bool,
        preview_deadline_ms: u64,
        trailer_deadline_ms: u64,
    },
    /// Dwell satisfied; adapter is resolving a candidate.
    Resolving {
        title_id: String,
        generation: u64,
    },
    /// Trailer is playing muted in the preview.
    PlayingMuted {
        title_id: String,
        generation: u64,
        url: String,
        kind: TrailerKind,
    },
    /// Card is hovered but showing artwork only (no trailer / disabled /
    /// cooldown / failure). Stays until leave or a settings change that
    /// re-enables a `Disabled` card.
    ArtworkOnly {
        title_id: String,
        generation: u64,
        reason: ArtworkReason,
    },
}

impl HoverState {
    pub fn title_id(&self) -> Option<&str> {
        match self {
            HoverState::Idle => None,
            HoverState::Dwelling { title_id, .. }
            | HoverState::Resolving { title_id, .. }
            | HoverState::PlayingMuted { title_id, .. }
            | HoverState::ArtworkOnly { title_id, .. } => Some(title_id),
        }
    }

    pub fn generation(&self) -> Option<u64> {
        match self {
            HoverState::Idle => None,
            HoverState::Dwelling { generation, .. }
            | HoverState::Resolving { generation, .. }
            | HoverState::PlayingMuted { generation, .. }
            | HoverState::ArtworkOnly { generation, .. } => Some(*generation),
        }
    }
}

/// What the adapter must do, in order. Returned from every event handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoverEffect {
    /// Preview delay elapsed: open the preview card (artwork for now).
    OpenPreview { title_id: String, generation: u64 },
    /// Full dwell elapsed: look up an official trailer candidate and
    /// report back one `ResolveFinished` with this generation.
    ResolveTrailer { title_id: String, generation: u64 },
    /// Candidate passed policy: start muted inline playback of `url`.
    StartMuted {
        title_id: String,
        generation: u64,
        url: String,
        kind: TrailerKind,
    },
    /// Stop playback immediately and tear the player down.
    Stop { title_id: String, generation: u64 },
    /// Abandon an in-flight resolve (its result will be ignored anyway).
    CancelResolve { title_id: String, generation: u64 },
    /// Keep the card up but show artwork; tear down any player for this
    /// title/generation.
    ShowArtwork {
        title_id: String,
        generation: u64,
        reason: ArtworkReason,
    },
}

/// Adapter's answer to a `ResolveTrailer` effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveOutcome {
    /// A candidate URL plus its provenance attestation. Core re-checks the
    /// URL against policy; the adapter cannot bypass classification.
    Candidate {
        url: String,
        provenance: SourceProvenance,
    },
    /// Provider definitively has no trailer for this title.
    NoTrailer,
    /// Lookup failed (network/provider error). Cooldown applies.
    Failed,
}

/// Inputs to the machine. All timestamps are monotonic milliseconds from
/// the adapter's clock; core never reads a clock itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoverEvent {
    Enter {
        title_id: String,
        now_ms: u64,
    },
    Leave {
        title_id: String,
        now_ms: u64,
    },
    /// Pointer left the window / focus lost: same as leaving everything.
    LeaveAll {
        now_ms: u64,
    },
    /// Any scroll of the underlying list cancels hover immediately.
    Scroll {
        now_ms: u64,
    },
    /// Clock tick (frame loop or scheduled wake-up at `next_deadline_ms`).
    Tick {
        now_ms: u64,
    },
    SettingsChanged {
        settings: HoverTrailerSettings,
        now_ms: u64,
    },
    ResolveFinished {
        title_id: String,
        generation: u64,
        outcome: ResolveOutcome,
        now_ms: u64,
    },
    PlaybackFailed {
        title_id: String,
        generation: u64,
        now_ms: u64,
    },
    PlaybackEnded {
        title_id: String,
        generation: u64,
        now_ms: u64,
    },
}

/// The hover-trailer state machine. One instance per browsing surface;
/// it tracks at most one hovered title, so at most one trailer can play.
#[derive(Debug, Clone)]
pub struct HoverTrailer {
    settings: HoverTrailerSettings,
    state: HoverState,
    /// Monotonic session counter. Bumped for every new hover session and
    /// every cancellation, so any in-flight resolve from an older session
    /// is recognisably stale.
    generation: u64,
    /// title_id -> cooldown expiry (ms). Covers failures, rejected
    /// sources, and known no-trailer titles.
    cooldown_until: HashMap<String, u64>,
}

impl Default for HoverTrailer {
    fn default() -> Self {
        Self::new(HoverTrailerSettings::default())
    }
}

impl HoverTrailer {
    pub fn new(settings: HoverTrailerSettings) -> Self {
        Self {
            settings,
            state: HoverState::Idle,
            generation: 0,
            cooldown_until: HashMap::new(),
        }
    }

    pub fn state(&self) -> &HoverState {
        &self.state
    }

    pub fn settings(&self) -> HoverTrailerSettings {
        self.settings
    }

    pub fn is_playing(&self) -> bool {
        matches!(self.state, HoverState::PlayingMuted { .. })
    }

    /// Next timestamp at which a `Tick` could change anything, so the
    /// adapter can schedule one wake-up instead of polling every frame.
    pub fn next_deadline_ms(&self) -> Option<u64> {
        match &self.state {
            HoverState::Dwelling {
                preview_open: false,
                preview_deadline_ms,
                ..
            } => Some(*preview_deadline_ms),
            HoverState::Dwelling {
                preview_open: true,
                trailer_deadline_ms,
                ..
            } => Some(*trailer_deadline_ms),
            _ => None,
        }
    }

    /// Cooldown expiry for a title, if it is currently cooling down at
    /// `now_ms`. Exposed for diagnostics/UI; not needed by the adapter.
    pub fn cooldown_until_ms(&self, title_id: &str, now_ms: u64) -> Option<u64> {
        self.cooldown_until
            .get(title_id)
            .copied()
            .filter(|until| now_ms < *until)
    }

    pub fn handle(&mut self, event: HoverEvent) -> Vec<HoverEffect> {
        match event {
            HoverEvent::Enter { title_id, now_ms } => self.on_enter(&title_id, now_ms),
            HoverEvent::Leave { title_id, now_ms } => self.on_leave(&title_id, now_ms),
            HoverEvent::LeaveAll { now_ms } => self.on_leave_all(now_ms),
            HoverEvent::Scroll { now_ms } => self.on_scroll(now_ms),
            HoverEvent::Tick { now_ms } => self.on_tick(now_ms),
            HoverEvent::SettingsChanged { settings, now_ms } => {
                self.on_settings_changed(settings, now_ms)
            }
            HoverEvent::ResolveFinished {
                title_id,
                generation,
                outcome,
                now_ms,
            } => self.on_resolve_finished(&title_id, generation, outcome, now_ms),
            HoverEvent::PlaybackFailed {
                title_id,
                generation,
                now_ms,
            } => self.on_playback_failed(&title_id, generation, now_ms),
            HoverEvent::PlaybackEnded {
                title_id,
                generation,
                now_ms,
            } => self.on_playback_ended(&title_id, generation, now_ms),
        }
    }

    fn next_generation(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.generation = 1;
        }
        self.generation
    }

    /// Effects needed to silence whatever the current state is doing
    /// (stop playback / cancel resolve), tagged with the old generation.
    fn silence_current(&self) -> Vec<HoverEffect> {
        match &self.state {
            HoverState::PlayingMuted {
                title_id,
                generation,
                ..
            } => vec![HoverEffect::Stop {
                title_id: title_id.clone(),
                generation: *generation,
            }],
            HoverState::Resolving {
                title_id,
                generation,
            } => vec![HoverEffect::CancelResolve {
                title_id: title_id.clone(),
                generation: *generation,
            }],
            _ => Vec::new(),
        }
    }

    fn prune_cooldowns(&mut self, now_ms: u64) {
        self.cooldown_until.retain(|_, until| now_ms < *until);
    }

    fn start_dwelling(&mut self, title_id: &str, now_ms: u64) {
        let generation = self.next_generation();
        let preview_deadline_ms = now_ms.saturating_add(self.settings.preview_delay());
        let trailer_deadline_ms = preview_deadline_ms.saturating_add(self.settings.trailer_dwell());
        self.state = HoverState::Dwelling {
            title_id: title_id.to_string(),
            generation,
            preview_open: false,
            preview_deadline_ms,
            trailer_deadline_ms,
        };
    }

    pub fn on_enter(&mut self, title_id: &str, now_ms: u64) -> Vec<HoverEffect> {
        // Duplicate enter for the already-hovered card (re-render, pointer
        // jitter inside the card): never reset the dwell.
        if self.state.title_id() == Some(title_id) {
            return Vec::new();
        }
        // One at a time: silence the previous card first.
        let mut effects = self.silence_current();
        self.prune_cooldowns(now_ms);

        if !self.settings.effective_enabled() {
            let generation = self.next_generation();
            self.state = HoverState::ArtworkOnly {
                title_id: title_id.to_string(),
                generation,
                reason: ArtworkReason::Disabled,
            };
            effects.push(HoverEffect::ShowArtwork {
                title_id: title_id.to_string(),
                generation,
                reason: ArtworkReason::Disabled,
            });
            return effects;
        }
        if let Some(until) = self.cooldown_until_ms(title_id, now_ms) {
            let generation = self.next_generation();
            let reason = ArtworkReason::Cooldown { until_ms: until };
            self.state = HoverState::ArtworkOnly {
                title_id: title_id.to_string(),
                generation,
                reason: reason.clone(),
            };
            effects.push(HoverEffect::ShowArtwork {
                title_id: title_id.to_string(),
                generation,
                reason,
            });
            return effects;
        }
        self.start_dwelling(title_id, now_ms);
        effects
    }

    pub fn on_leave(&mut self, title_id: &str, _now_ms: u64) -> Vec<HoverEffect> {
        // A stale leave for a card we already moved off must not cancel
        // the card now hovered.
        if self.state.title_id() != Some(title_id) {
            return Vec::new();
        }
        let effects = self.silence_current();
        self.next_generation(); // invalidate any in-flight resolve
        self.state = HoverState::Idle;
        effects
    }

    pub fn on_leave_all(&mut self, _now_ms: u64) -> Vec<HoverEffect> {
        if matches!(self.state, HoverState::Idle) {
            return Vec::new();
        }
        let effects = self.silence_current();
        self.next_generation();
        self.state = HoverState::Idle;
        effects
    }

    pub fn on_scroll(&mut self, now_ms: u64) -> Vec<HoverEffect> {
        // Scrolling moves cards under a stationary pointer; hover intent
        // is gone. Stop instantly, same as leaving.
        self.on_leave_all(now_ms)
    }

    pub fn on_tick(&mut self, now_ms: u64) -> Vec<HoverEffect> {
        let (title_id, generation, preview_open, preview_deadline_ms, trailer_deadline_ms) =
            match &self.state {
                HoverState::Dwelling {
                    title_id,
                    generation,
                    preview_open,
                    preview_deadline_ms,
                    trailer_deadline_ms,
                } => (
                    title_id.clone(),
                    *generation,
                    *preview_open,
                    *preview_deadline_ms,
                    *trailer_deadline_ms,
                ),
                // Idle/resolving/playing/artwork: ticks change nothing.
                // In particular a cooldown expiring mid-hover does not
                // suddenly start a trailer; leave + re-enter retries.
                _ => return Vec::new(),
            };

        let mut effects = Vec::new();
        let mut preview_open = preview_open;
        if !preview_open && now_ms >= preview_deadline_ms {
            preview_open = true;
            effects.push(HoverEffect::OpenPreview {
                title_id: title_id.clone(),
                generation,
            });
        }
        if preview_open && now_ms >= trailer_deadline_ms {
            // A late tick may cross both deadlines; effects stay ordered
            // (preview first, then resolve) in a single batch.
            self.state = HoverState::Resolving {
                title_id: title_id.clone(),
                generation,
            };
            effects.push(HoverEffect::ResolveTrailer {
                title_id,
                generation,
            });
            return effects;
        }
        if preview_open {
            self.state = HoverState::Dwelling {
                title_id,
                generation,
                preview_open: true,
                preview_deadline_ms,
                trailer_deadline_ms,
            };
        }
        effects
    }

    pub fn on_settings_changed(
        &mut self,
        settings: HoverTrailerSettings,
        now_ms: u64,
    ) -> Vec<HoverEffect> {
        self.settings = settings;
        if !settings.effective_enabled() {
            // Turning off (or reduced-motion / data-saver kicking in) stops
            // a dwelling/resolving/playing trailer instantly; the card
            // stays up showing artwork. Artwork-only states are untouched
            // so their original reason (cooldown, no-trailer) survives.
            match &self.state {
                HoverState::Dwelling { .. }
                | HoverState::Resolving { .. }
                | HoverState::PlayingMuted { .. } => {
                    let title_id = self.state.title_id().unwrap_or_default().to_string();
                    let generation = self.state.generation().unwrap_or_default();
                    let mut effects = self.silence_current();
                    self.state = HoverState::ArtworkOnly {
                        title_id: title_id.clone(),
                        generation,
                        reason: ArtworkReason::Disabled,
                    };
                    effects.push(HoverEffect::ShowArtwork {
                        title_id,
                        generation,
                        reason: ArtworkReason::Disabled,
                    });
                    effects
                }
                _ => Vec::new(),
            }
        } else if let HoverState::ArtworkOnly {
            title_id,
            reason: ArtworkReason::Disabled,
            ..
        } = &self.state
        {
            // Re-enabled while still hovering a disabled card: start a
            // fresh full dwell rather than playing immediately, unless the
            // title entered cooldown meanwhile.
            let title_id = title_id.clone();
            self.prune_cooldowns(now_ms);
            if let Some(until) = self.cooldown_until_ms(&title_id, now_ms) {
                let generation = self.next_generation();
                let reason = ArtworkReason::Cooldown { until_ms: until };
                self.state = HoverState::ArtworkOnly {
                    title_id: title_id.clone(),
                    generation,
                    reason: reason.clone(),
                };
                vec![HoverEffect::ShowArtwork {
                    title_id,
                    generation,
                    reason,
                }]
            } else {
                self.start_dwelling(&title_id, now_ms);
                Vec::new()
            }
        } else {
            // Dwell-duration changes apply to the next hover; in-flight
            // deadlines are not retroactively moved.
            Vec::new()
        }
    }

    pub fn on_resolve_finished(
        &mut self,
        title_id: &str,
        generation: u64,
        outcome: ResolveOutcome,
        now_ms: u64,
    ) -> Vec<HoverEffect> {
        // Stale result (pointer moved on, scrolled, settings flipped, or a
        // newer session for the same title): ignore completely.
        match &self.state {
            HoverState::Resolving {
                title_id: current,
                generation: current_generation,
            } if current == title_id && *current_generation == generation => {}
            _ => return Vec::new(),
        }

        match outcome {
            ResolveOutcome::Candidate { url, provenance } => {
                match classify_trailer_url(&url, provenance) {
                    classification if classification.is_official() => {
                        let playable = classification
                            .playable_url()
                            .unwrap_or_default()
                            .to_string();
                        let kind = classification.kind().unwrap_or(TrailerKind::YouTubeEmbed);
                        self.state = HoverState::PlayingMuted {
                            title_id: title_id.to_string(),
                            generation,
                            url: playable.clone(),
                            kind,
                        };
                        vec![HoverEffect::StartMuted {
                            title_id: title_id.to_string(),
                            generation,
                            url: playable,
                            kind,
                        }]
                    }
                    TrailerClassification::Rejected(reason) => {
                        self.cooldown_until.insert(
                            title_id.to_string(),
                            now_ms.saturating_add(self.settings.failure_cooldown()),
                        );
                        let artwork = ArtworkReason::RejectedSource(reason);
                        self.state = HoverState::ArtworkOnly {
                            title_id: title_id.to_string(),
                            generation,
                            reason: artwork.clone(),
                        };
                        vec![HoverEffect::ShowArtwork {
                            title_id: title_id.to_string(),
                            generation,
                            reason: artwork,
                        }]
                    }
                    // is_official() covered both accepted variants above.
                    _ => Vec::new(),
                }
            }
            ResolveOutcome::NoTrailer => {
                self.cooldown_until.insert(
                    title_id.to_string(),
                    now_ms.saturating_add(self.settings.no_trailer_cooldown()),
                );
                self.state = HoverState::ArtworkOnly {
                    title_id: title_id.to_string(),
                    generation,
                    reason: ArtworkReason::NoTrailer,
                };
                vec![HoverEffect::ShowArtwork {
                    title_id: title_id.to_string(),
                    generation,
                    reason: ArtworkReason::NoTrailer,
                }]
            }
            ResolveOutcome::Failed => {
                self.cooldown_until.insert(
                    title_id.to_string(),
                    now_ms.saturating_add(self.settings.failure_cooldown()),
                );
                self.state = HoverState::ArtworkOnly {
                    title_id: title_id.to_string(),
                    generation,
                    reason: ArtworkReason::ResolveFailed,
                };
                vec![HoverEffect::ShowArtwork {
                    title_id: title_id.to_string(),
                    generation,
                    reason: ArtworkReason::ResolveFailed,
                }]
            }
        }
    }

    pub fn on_playback_failed(
        &mut self,
        title_id: &str,
        generation: u64,
        now_ms: u64,
    ) -> Vec<HoverEffect> {
        match &self.state {
            HoverState::PlayingMuted {
                title_id: current,
                generation: current_generation,
                ..
            } if current == title_id && *current_generation == generation => {}
            _ => return Vec::new(),
        }
        self.cooldown_until.insert(
            title_id.to_string(),
            now_ms.saturating_add(self.settings.failure_cooldown()),
        );
        self.state = HoverState::ArtworkOnly {
            title_id: title_id.to_string(),
            generation,
            reason: ArtworkReason::PlaybackFailed,
        };
        // No Stop effect: the player already failed; ShowArtwork tells the
        // adapter to tear it down and show artwork.
        vec![HoverEffect::ShowArtwork {
            title_id: title_id.to_string(),
            generation,
            reason: ArtworkReason::PlaybackFailed,
        }]
    }

    pub fn on_playback_ended(
        &mut self,
        title_id: &str,
        generation: u64,
        _now_ms: u64,
    ) -> Vec<HoverEffect> {
        match &self.state {
            HoverState::PlayingMuted {
                title_id: current,
                generation: current_generation,
                ..
            } if current == title_id && *current_generation == generation => {}
            _ => return Vec::new(),
        }
        // No cooldown: the trailer exists and worked. Re-hover replays it.
        self.state = HoverState::ArtworkOnly {
            title_id: title_id.to_string(),
            generation,
            reason: ArtworkReason::Ended,
        };
        vec![HoverEffect::ShowArtwork {
            title_id: title_id.to_string(),
            generation,
            reason: ArtworkReason::Ended,
        }]
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const OFFICIAL: SourceProvenance = SourceProvenance::OfficialProviderMetadata;
    const YT_URL: &str = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
    const YT_ID: &str = "dQw4w9WgXcQ";

    fn rejected(url: &str, provenance: SourceProvenance) -> RejectReason {
        match classify_trailer_url(url, provenance) {
            TrailerClassification::Rejected(reason) => reason,
            other => panic!("expected rejection for {url}, got {other:?}"),
        }
    }

    // --- source policy -----------------------------------------------------

    #[test]
    fn accepts_youtube_watch_embed_shorts_and_short_urls() {
        for url in [
            YT_URL,
            "https://youtube.com/watch?v=dQw4w9WgXcQ&list=PL123",
            "https://m.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/embed/dQw4w9WgXcQ",
            "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ?t=3",
        ] {
            match classify_trailer_url(url, OFFICIAL) {
                TrailerClassification::OfficialYouTubeId { id, embed_url } => {
                    assert_eq!(id, YT_ID, "{url}");
                    assert!(
                        embed_url.starts_with("https://www.youtube-nocookie.com/embed/"),
                        "{embed_url}"
                    );
                    assert!(embed_url.contains("mute=1"), "{embed_url}");
                }
                other => panic!("expected youtube id for {url}, got {other:?}"),
            }
        }
    }

    #[test]
    fn accepts_apple_direct_mp4_and_webm() {
        for (url, container) in [
            (
                "https://trailers.apple.com/movies/x/trailer.mp4",
                TrailerContainer::Mp4,
            ),
            (
                "https://tv.apple.com/trailers/x/trailer.webm?token=abc",
                TrailerContainer::WebM,
            ),
            (
                "https://is1-ssl.mzstatic.com/video/trailer.MP4",
                TrailerContainer::Mp4,
            ),
        ] {
            match classify_trailer_url(url, OFFICIAL) {
                TrailerClassification::OfficialDirect {
                    url: accepted,
                    container: got,
                    ..
                } => {
                    assert_eq!(accepted, url);
                    assert_eq!(got, container);
                }
                other => panic!("expected direct for {url}, got {other:?}"),
            }
        }
    }

    #[test]
    fn accepts_archive_org_public_domain_download() {
        let url = "https://archive.org/download/night_of_the_living_dead/trailer.mp4";
        assert!(classify_trailer_url(url, SourceProvenance::PublicDomain).is_official());
        let sub = "https://ia800300.us.archive.org/download/x/y.webm";
        assert!(classify_trailer_url(sub, SourceProvenance::PublicDomain).is_official());
    }

    #[test]
    fn rejects_http_and_other_schemes() {
        assert_eq!(
            rejected("http://trailers.apple.com/x.mp4", OFFICIAL),
            RejectReason::NotHttps
        );
        assert_eq!(
            rejected("http://www.youtube.com/watch?v=dQw4w9WgXcQ", OFFICIAL),
            RejectReason::NotHttps
        );
        assert_eq!(
            rejected("file:///etc/passwd.mp4", OFFICIAL),
            RejectReason::NotHttps
        );
        assert_eq!(
            rejected("data:video/mp4;base64,AAAA", OFFICIAL),
            RejectReason::MalformedUrl
        );
    }

    #[test]
    fn rejects_credentials_and_nonstandard_ports() {
        assert_eq!(
            rejected("https://user:pass@trailers.apple.com/x.mp4", OFFICIAL),
            RejectReason::CredentialsPresent
        );
        assert_eq!(
            rejected("https://trailers.apple.com@evil.example/x.mp4", OFFICIAL),
            RejectReason::CredentialsPresent
        );
        assert_eq!(
            rejected("https://trailers.apple.com:8443/x.mp4", OFFICIAL),
            RejectReason::NonStandardPort
        );
        assert!(
            classify_trailer_url("https://trailers.apple.com:443/x.mp4", OFFICIAL).is_official()
        );
    }

    #[test]
    fn rejects_private_local_and_ip_hosts() {
        for url in [
            "https://127.0.0.1/x.mp4",
            "https://10.0.0.5/x.mp4",
            "https://192.168.1.10/x.mp4",
            "https://172.16.0.9/x.mp4",
            "https://169.254.1.1/x.mp4",
            "https://100.64.1.1/x.mp4",
            "https://[::1]/x.mp4",
            "https://[fd00::1]/x.mp4",
            "https://[fe80::1]/x.mp4",
            "https://localhost/x.mp4",
            "https://nas.local/x.mp4",
            "https://box.internal/x.mp4",
        ] {
            assert_eq!(
                rejected(url, OFFICIAL),
                RejectReason::PrivateOrLocalHost,
                "{url}"
            );
        }
        assert_eq!(
            rejected("https://8.8.8.8/x.mp4", OFFICIAL),
            RejectReason::IpLiteralHost
        );
    }

    #[test]
    fn rejects_torrents_and_info_hashes() {
        assert_eq!(
            rejected(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
                OFFICIAL
            ),
            RejectReason::TorrentOrInfoHash
        );
        assert_eq!(
            rejected("https://trailers.apple.com/x.torrent", OFFICIAL),
            RejectReason::TorrentOrInfoHash
        );
        assert_eq!(
            rejected(
                "https://trailers.apple.com/x.mp4?infoHash=0123456789abcdef",
                OFFICIAL
            ),
            RejectReason::TorrentOrInfoHash
        );
    }

    #[test]
    fn rejects_extracted_youtube_streams() {
        assert_eq!(
            rejected(
                "https://rr1---sn-abc.googlevideo.com/videoplayback?id=x",
                OFFICIAL
            ),
            RejectReason::StreamExtractionNotAllowed
        );
    }

    #[test]
    fn rejects_unknown_and_lookalike_hosts() {
        for url in [
            "https://evil.example/x.mp4",
            "https://apple.com.evil.example/x.mp4",
            "https://evilapple.com/x.mp4",
            "https://notyoutube.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com.evil.example/watch?v=dQw4w9WgXcQ",
            // Generic shared CDNs prove nothing about the tenant.
            "https://d123.cloudfront.net/x.mp4",
            "https://x.akamaized.net/x.mp4",
            "https://vimeo.com/123456789",
        ] {
            assert_eq!(rejected(url, OFFICIAL), RejectReason::UnknownHost, "{url}");
        }
    }

    #[test]
    fn rejects_unsupported_containers() {
        for url in [
            "https://trailers.apple.com/x.mov",
            "https://trailers.apple.com/x.m3u8",
            "https://trailers.apple.com/x.mp4.exe",
            "https://trailers.apple.com/watch",
        ] {
            assert_eq!(
                rejected(url, OFFICIAL),
                RejectReason::UnsupportedContainer,
                "{url}"
            );
        }
    }

    #[test]
    fn rejects_bad_youtube_ids_and_paths() {
        for url in [
            "https://www.youtube.com/watch?v=short",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQQ",
            "https://www.youtube.com/watch",
            "https://www.youtube.com/embed/dQw4w9WgXc!",
            "https://www.youtube.com/results?search_query=trailer",
            "https://youtu.be/",
            "https://youtu.be/dQw4w9WgXcQ/extra",
        ] {
            assert_eq!(
                rejected(url, OFFICIAL),
                RejectReason::InvalidYouTubeId,
                "{url}"
            );
        }
    }

    #[test]
    fn provenance_is_required_and_must_match_host_class() {
        assert_eq!(
            rejected(YT_URL, SourceProvenance::Unknown),
            RejectReason::ProvenanceNotOfficial
        );
        assert_eq!(
            rejected(
                "https://trailers.apple.com/x.mp4",
                SourceProvenance::Unknown
            ),
            RejectReason::ProvenanceNotOfficial
        );
        // archive.org without public-domain attestation: no.
        assert_eq!(
            rejected("https://archive.org/download/x/y.mp4", OFFICIAL),
            RejectReason::ProvenanceMismatch
        );
        // Public-domain claim on a studio CDN / YouTube: mismatch.
        assert_eq!(
            rejected(
                "https://trailers.apple.com/x.mp4",
                SourceProvenance::PublicDomain
            ),
            RejectReason::ProvenanceMismatch
        );
        assert_eq!(
            rejected(YT_URL, SourceProvenance::PublicDomain),
            RejectReason::ProvenanceMismatch
        );
        // archive.org outside /download/ is not a direct file.
        assert_eq!(
            rejected(
                "https://archive.org/details/some_item",
                SourceProvenance::PublicDomain
            ),
            RejectReason::UnknownHost
        );
    }

    #[test]
    fn rejects_malformed_urls() {
        for url in [
            "",
            "not a url",
            "https://trailers.apple.com/x y.mp4",
            "https://trailers.apple.com\\x.mp4",
            "trailers.apple.com/x.mp4",
            "https:///x.mp4",
        ] {
            assert_eq!(
                rejected(url, OFFICIAL),
                RejectReason::MalformedUrl,
                "{url:?}"
            );
        }
    }

    // --- settings ----------------------------------------------------------

    #[test]
    fn defaults_on_with_platform_forces_off() {
        let settings = HoverTrailerSettings::default();
        assert!(settings.enabled);
        assert!(settings.effective_enabled());
        assert_eq!(settings.preview_delay_ms, 400);
        assert_eq!(settings.trailer_dwell_ms, 600);

        let reduced = HoverTrailerSettings {
            reduced_motion: true,
            ..settings
        };
        assert!(!reduced.effective_enabled());
        assert_eq!(
            reduced.disabled_reason(),
            Some(DisabledReason::ReducedMotion)
        );

        let saver = HoverTrailerSettings {
            data_saver: true,
            ..settings
        };
        assert_eq!(saver.disabled_reason(), Some(DisabledReason::DataSaver));

        let off = HoverTrailerSettings {
            enabled: false,
            reduced_motion: true,
            ..settings
        };
        assert_eq!(off.disabled_reason(), Some(DisabledReason::UserOff));
    }

    // --- state machine helpers ----------------------------------------------

    fn machine() -> HoverTrailer {
        HoverTrailer::default()
    }

    /// Drive a title all the way to Resolving; returns its generation.
    fn drive_to_resolving(m: &mut HoverTrailer, title: &str, start_ms: u64) -> u64 {
        assert!(m.on_enter(title, start_ms).is_empty());
        let effects = m.on_tick(start_ms + 400);
        assert_eq!(
            effects,
            vec![HoverEffect::OpenPreview {
                title_id: title.to_string(),
                generation: m.state().generation().unwrap(),
            }]
        );
        let effects = m.on_tick(start_ms + 1_000);
        match effects.as_slice() {
            [HoverEffect::ResolveTrailer { generation, .. }] => *generation,
            other => panic!("expected ResolveTrailer, got {other:?}"),
        }
    }

    fn drive_to_playing(m: &mut HoverTrailer, title: &str, start_ms: u64) -> u64 {
        let generation = drive_to_resolving(m, title, start_ms);
        let effects = m.on_resolve_finished(
            title,
            generation,
            ResolveOutcome::Candidate {
                url: YT_URL.to_string(),
                provenance: OFFICIAL,
            },
            start_ms + 1_100,
        );
        assert!(matches!(
            effects.as_slice(),
            [HoverEffect::StartMuted {
                kind: TrailerKind::YouTubeEmbed,
                ..
            }]
        ));
        assert!(m.is_playing());
        generation
    }

    // --- state machine -------------------------------------------------------

    #[test]
    fn dwell_opens_preview_then_resolves_then_plays_muted() {
        let mut m = machine();
        assert!(m.on_enter("a", 0).is_empty());
        assert_eq!(m.next_deadline_ms(), Some(400));
        assert!(m.on_tick(399).is_empty());
        assert_eq!(
            m.on_tick(400),
            vec![HoverEffect::OpenPreview {
                title_id: "a".to_string(),
                generation: 1,
            }]
        );
        assert_eq!(m.next_deadline_ms(), Some(1_000));
        assert!(m.on_tick(999).is_empty());
        assert_eq!(
            m.on_tick(1_000),
            vec![HoverEffect::ResolveTrailer {
                title_id: "a".to_string(),
                generation: 1,
            }]
        );
        assert_eq!(m.next_deadline_ms(), None);

        let effects = m.on_resolve_finished(
            "a",
            1,
            ResolveOutcome::Candidate {
                url: "https://trailers.apple.com/x.mp4".to_string(),
                provenance: OFFICIAL,
            },
            1_050,
        );
        assert_eq!(
            effects,
            vec![HoverEffect::StartMuted {
                title_id: "a".to_string(),
                generation: 1,
                url: "https://trailers.apple.com/x.mp4".to_string(),
                kind: TrailerKind::Direct(TrailerContainer::Mp4),
            }]
        );
        assert!(m.is_playing());
    }

    #[test]
    fn late_tick_crosses_both_deadlines_in_order() {
        let mut m = machine();
        m.on_enter("a", 0);
        let effects = m.on_tick(5_000);
        assert_eq!(effects.len(), 2);
        assert!(matches!(effects[0], HoverEffect::OpenPreview { .. }));
        assert!(matches!(effects[1], HoverEffect::ResolveTrailer { .. }));
    }

    #[test]
    fn quick_pass_through_never_resolves() {
        let mut m = machine();
        m.on_enter("a", 0);
        assert!(m.on_tick(200).is_empty());
        assert!(m.on_leave("a", 250).is_empty());
        assert_eq!(m.state(), &HoverState::Idle);
        assert!(m.on_tick(10_000).is_empty());
    }

    #[test]
    fn duplicate_enter_does_not_reset_dwell() {
        let mut m = machine();
        m.on_enter("a", 0);
        assert!(m.on_enter("a", 300).is_empty());
        // Preview still opens at the original 400 ms deadline.
        assert_eq!(m.on_tick(400).len(), 1);
    }

    #[test]
    fn leave_while_playing_stops_instantly() {
        let mut m = machine();
        let generation = drive_to_playing(&mut m, "a", 0);
        assert_eq!(
            m.on_leave("a", 2_000),
            vec![HoverEffect::Stop {
                title_id: "a".to_string(),
                generation,
            }]
        );
        assert_eq!(m.state(), &HoverState::Idle);
    }

    #[test]
    fn leave_while_resolving_cancels_and_stale_result_is_ignored() {
        let mut m = machine();
        let generation = drive_to_resolving(&mut m, "a", 0);
        assert_eq!(
            m.on_leave("a", 1_100),
            vec![HoverEffect::CancelResolve {
                title_id: "a".to_string(),
                generation,
            }]
        );
        let effects = m.on_resolve_finished(
            "a",
            generation,
            ResolveOutcome::Candidate {
                url: YT_URL.to_string(),
                provenance: OFFICIAL,
            },
            1_200,
        );
        assert!(effects.is_empty());
        assert_eq!(m.state(), &HoverState::Idle);
    }

    #[test]
    fn scroll_stops_playback_and_cancels_dwell() {
        let mut m = machine();
        let generation = drive_to_playing(&mut m, "a", 0);
        assert_eq!(
            m.on_scroll(2_000),
            vec![HoverEffect::Stop {
                title_id: "a".to_string(),
                generation,
            }]
        );
        assert_eq!(m.state(), &HoverState::Idle);

        m.on_enter("b", 3_000);
        assert!(m.on_scroll(3_100).is_empty());
        assert_eq!(m.state(), &HoverState::Idle);
        assert!(m.on_tick(10_000).is_empty());
        // Scroll while idle is a no-op.
        assert!(m.on_scroll(11_000).is_empty());
    }

    #[test]
    fn new_target_cancels_old_and_ignores_its_stale_resolve() {
        let mut m = machine();
        let old_generation = drive_to_resolving(&mut m, "a", 0);
        // Pointer moves to b before a resolves.
        let effects = m.on_enter("b", 1_100);
        assert_eq!(
            effects,
            vec![HoverEffect::CancelResolve {
                title_id: "a".to_string(),
                generation: old_generation,
            }]
        );
        // a's late result must not start anything.
        assert!(m
            .on_resolve_finished(
                "a",
                old_generation,
                ResolveOutcome::Candidate {
                    url: YT_URL.to_string(),
                    provenance: OFFICIAL,
                },
                1_200,
            )
            .is_empty());
        // A stale leave for a must not cancel b's dwell.
        assert!(m.on_leave("a", 1_300).is_empty());
        let effects = m.on_tick(2_100); // b: 1100 + 1000
        assert!(matches!(
            effects.as_slice(),
            [HoverEffect::OpenPreview { .. }, HoverEffect::ResolveTrailer { title_id, .. }]
                if title_id == "b"
        ));
    }

    #[test]
    fn new_target_stops_playing_trailer_first() {
        let mut m = machine();
        let generation = drive_to_playing(&mut m, "a", 0);
        assert_eq!(
            m.on_enter("b", 2_000),
            vec![HoverEffect::Stop {
                title_id: "a".to_string(),
                generation,
            }]
        );
        assert!(!m.is_playing());
        assert_eq!(m.state().title_id(), Some("b"));
    }

    #[test]
    fn same_title_reenter_gets_fresh_generation() {
        let mut m = machine();
        let old_generation = drive_to_resolving(&mut m, "a", 0);
        m.on_leave("a", 1_100);
        let new_generation = drive_to_resolving(&mut m, "a", 2_000);
        assert_ne!(old_generation, new_generation);
        assert!(m
            .on_resolve_finished(
                "a",
                old_generation,
                ResolveOutcome::Candidate {
                    url: YT_URL.to_string(),
                    provenance: OFFICIAL,
                },
                3_100,
            )
            .is_empty());
        assert!(matches!(m.state(), HoverState::Resolving { .. }));
    }

    #[test]
    fn disabled_enter_shows_artwork_and_never_resolves() {
        for settings in [
            HoverTrailerSettings {
                enabled: false,
                ..Default::default()
            },
            HoverTrailerSettings {
                reduced_motion: true,
                ..Default::default()
            },
            HoverTrailerSettings {
                data_saver: true,
                ..Default::default()
            },
        ] {
            let mut m = HoverTrailer::new(settings);
            let effects = m.on_enter("a", 0);
            assert!(matches!(
                effects.as_slice(),
                [HoverEffect::ShowArtwork {
                    reason: ArtworkReason::Disabled,
                    ..
                }]
            ));
            assert!(m.on_tick(10_000).is_empty());
            assert_eq!(m.next_deadline_ms(), None);
        }
    }

    #[test]
    fn settings_off_mid_playback_stops_and_shows_artwork() {
        let mut m = machine();
        let generation = drive_to_playing(&mut m, "a", 0);
        let effects = m.on_settings_changed(
            HoverTrailerSettings {
                reduced_motion: true,
                ..Default::default()
            },
            2_000,
        );
        assert_eq!(
            effects,
            vec![
                HoverEffect::Stop {
                    title_id: "a".to_string(),
                    generation,
                },
                HoverEffect::ShowArtwork {
                    title_id: "a".to_string(),
                    generation,
                    reason: ArtworkReason::Disabled,
                },
            ]
        );
        assert!(!m.is_playing());
    }

    #[test]
    fn settings_off_mid_resolve_cancels_and_result_is_stale() {
        let mut m = machine();
        let generation = drive_to_resolving(&mut m, "a", 0);
        let effects = m.on_settings_changed(
            HoverTrailerSettings {
                enabled: false,
                ..Default::default()
            },
            1_100,
        );
        assert!(matches!(
            effects.as_slice(),
            [
                HoverEffect::CancelResolve { .. },
                HoverEffect::ShowArtwork {
                    reason: ArtworkReason::Disabled,
                    ..
                }
            ]
        ));
        assert!(m
            .on_resolve_finished(
                "a",
                generation,
                ResolveOutcome::Candidate {
                    url: YT_URL.to_string(),
                    provenance: OFFICIAL,
                },
                1_200,
            )
            .is_empty());
    }

    #[test]
    fn reenabling_while_hovering_restarts_full_dwell() {
        let mut m = HoverTrailer::new(HoverTrailerSettings {
            enabled: false,
            ..Default::default()
        });
        m.on_enter("a", 0);
        assert!(m
            .on_settings_changed(HoverTrailerSettings::default(), 5_000)
            .is_empty());
        // Fresh dwell from 5000: preview at 5400, resolve at 6000.
        assert!(m.on_tick(5_399).is_empty());
        assert_eq!(m.on_tick(5_400).len(), 1);
        assert!(matches!(
            m.on_tick(6_000).as_slice(),
            [HoverEffect::ResolveTrailer { .. }]
        ));
    }

    #[test]
    fn no_trailer_shows_artwork_and_cools_down() {
        let mut m = machine();
        let generation = drive_to_resolving(&mut m, "a", 0);
        let effects = m.on_resolve_finished("a", generation, ResolveOutcome::NoTrailer, 1_100);
        assert!(matches!(
            effects.as_slice(),
            [HoverEffect::ShowArtwork {
                reason: ArtworkReason::NoTrailer,
                ..
            }]
        ));
        // Leave + immediate re-hover: artwork only, no second resolve.
        m.on_leave("a", 1_200);
        let effects = m.on_enter("a", 1_300);
        assert!(matches!(
            effects.as_slice(),
            [HoverEffect::ShowArtwork {
                reason: ArtworkReason::Cooldown { .. },
                ..
            }]
        ));
        assert!(m.on_tick(10_000).is_empty());
        // Cooldown expiry mid-hover does not start anything by itself...
        let until = m.cooldown_until_ms("a", 1_300).unwrap();
        assert!(m.on_tick(until + 10_000).is_empty());
        // ...but leave + re-enter after expiry retries normally.
        m.on_leave("a", until + 10_000);
        assert!(m.on_enter("a", until + 10_100).is_empty());
        assert!(matches!(m.state(), HoverState::Dwelling { .. }));
    }

    #[test]
    fn resolve_failure_cools_down_per_title_only() {
        let mut m = machine();
        let generation = drive_to_resolving(&mut m, "a", 0);
        let effects = m.on_resolve_finished("a", generation, ResolveOutcome::Failed, 1_100);
        assert!(matches!(
            effects.as_slice(),
            [HoverEffect::ShowArtwork {
                reason: ArtworkReason::ResolveFailed,
                ..
            }]
        ));
        m.on_leave("a", 1_200);
        // Another title is unaffected by a's cooldown.
        assert!(m.on_enter("b", 1_300).is_empty());
        assert!(matches!(m.state(), HoverState::Dwelling { .. }));
        // a is still cooling down.
        m.on_leave("b", 1_400);
        assert!(matches!(
            m.on_enter("a", 1_500).as_slice(),
            [HoverEffect::ShowArtwork {
                reason: ArtworkReason::Cooldown { .. },
                ..
            }]
        ));
    }

    #[test]
    fn rejected_candidate_shows_artwork_and_cools_down() {
        let mut m = machine();
        let generation = drive_to_resolving(&mut m, "a", 0);
        let effects = m.on_resolve_finished(
            "a",
            generation,
            ResolveOutcome::Candidate {
                url: "https://evil.example/trailer.mp4".to_string(),
                provenance: OFFICIAL,
            },
            1_100,
        );
        assert_eq!(
            effects,
            vec![HoverEffect::ShowArtwork {
                title_id: "a".to_string(),
                generation,
                reason: ArtworkReason::RejectedSource(RejectReason::UnknownHost),
            }]
        );
        assert!(m.cooldown_until_ms("a", 1_100).is_some());
    }

    #[test]
    fn playback_failure_cools_down_ended_does_not() {
        let mut m = machine();
        let generation = drive_to_playing(&mut m, "a", 0);
        // Stale playback-failure is ignored.
        assert!(m.on_playback_failed("a", generation + 99, 1_500).is_empty());
        assert!(m.is_playing());
        let effects = m.on_playback_failed("a", generation, 2_000);
        assert!(matches!(
            effects.as_slice(),
            [HoverEffect::ShowArtwork {
                reason: ArtworkReason::PlaybackFailed,
                ..
            }]
        ));
        assert!(m.cooldown_until_ms("a", 2_000).is_some());

        let mut m = machine();
        let generation = drive_to_playing(&mut m, "a", 0);
        let effects = m.on_playback_ended("a", generation, 60_000);
        assert!(matches!(
            effects.as_slice(),
            [HoverEffect::ShowArtwork {
                reason: ArtworkReason::Ended,
                ..
            }]
        ));
        assert!(m.cooldown_until_ms("a", 60_000).is_none());
        // Re-hover after leaving replays from a fresh dwell.
        m.on_leave("a", 61_000);
        assert!(m.on_enter("a", 62_000).is_empty());
        assert!(matches!(m.state(), HoverState::Dwelling { .. }));
    }

    #[test]
    fn handle_dispatches_events() {
        let mut m = machine();
        assert!(m
            .handle(HoverEvent::Enter {
                title_id: "a".to_string(),
                now_ms: 0,
            })
            .is_empty());
        assert_eq!(m.handle(HoverEvent::Tick { now_ms: 400 }).len(), 1);
        assert_eq!(m.handle(HoverEvent::Scroll { now_ms: 500 }), Vec::new());
        assert_eq!(m.state(), &HoverState::Idle);
    }

    #[test]
    fn custom_dwell_and_clamping() {
        let settings = HoverTrailerSettings {
            preview_delay_ms: 100,
            trailer_dwell_ms: 200,
            ..Default::default()
        };
        let mut m = HoverTrailer::new(settings);
        m.on_enter("a", 1_000);
        assert_eq!(m.next_deadline_ms(), Some(1_100));
        assert_eq!(m.on_tick(1_100).len(), 1);
        assert_eq!(m.next_deadline_ms(), Some(1_300));

        // Absurd persisted values are clamped, not honoured.
        let settings = HoverTrailerSettings {
            preview_delay_ms: u64::MAX,
            trailer_dwell_ms: u64::MAX,
            ..Default::default()
        };
        let mut m = HoverTrailer::new(settings);
        m.on_enter("a", 0);
        assert_eq!(m.next_deadline_ms(), Some(5_000));
    }
}
