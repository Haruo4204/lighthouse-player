//! Bounded fetch-to-file for external (addon-supplied) subtitles.
//!
//! [`ResolvedSubtitle`] URLs are gate-passed at resolution time, but a
//! URL in hand is not a file the player may open: the engine must
//! never fetch addon-supplied URLs itself. This module is the missing
//! step — download through the hardened egress client, land the bytes
//! in a cache file, and hand the caller a local path (plus whatever
//! its encoding-detection hook made of the bytes).
//!
//! Rules, all enforced before a path is returned:
//! - Egress is re-checked at fetch time, not trusted from resolution:
//!   the URL must pass `lighthouse_addon::validate_addon_supplied_url`
//!   under the class derived from the addon's confirmed-local base
//!   (same-origin inherits the grant, everything else is public:
//!   `https`/443, global host, no credentials). The production
//!   transport is built internally from that class — there is no
//!   `with_client`/`with_transport` public constructor, so callers
//!   cannot supply a lax client to skip policy — and the final URL
//!   after redirects is re-validated against the same policy before
//!   the body is accepted.
//! - Bounded: a per-file byte cap (default and hard ceiling 8 MiB,
//!   matching the player's subtitle cap) enforced on
//!   `Content-Length` *and* while streaming chunks, a total cache
//!   bound enforced by LRU eviction, a TTL, and a fetch timeout.
//! - Only plausible subtitle payloads are cached: format is sniffed
//!   from content alone (WebVTT/ASS/SSA signatures, SRT cue
//!   timestamps). Neither the URL extension nor the content type —
//!   of the initial URL or of a cross-host redirect target — vouches
//!   for signature-less bytes; HTML/JSON/archive bodies, arbitrary
//!   binary, and unsupported content types are refused. The cached
//!   filename carries the sniffed format's extension so the player's
//!   demuxer selection works even when the URL lied or had none.
//!   Publish and cache-hit apply the same content criteria, so a
//!   published file always cache-hits while fresh; an expired but
//!   valid entry is served stale if the refetch fails and is never
//!   deleted before a refetch succeeds (prune still expires it).
//! - Hashed filenames (SHA-256 of the URL plus the language/
//!   declared-encoding hints that decide transcoding — a signed
//!   URL's token never appears on disk, and one hint's
//!   transcode cannot poison another hint's cache entry),
//!   atomic publish via a `create_new`
//!   temp file with a random suffix (a pre-planted symlink at a
//!   guessed temp name is never followed) + rename in the same
//!   directory, and no partial file left behind on any failure
//!   (egress, status, size, format, timeout, encoding hook).
//! - Encoding detection is a caller hook: this crate must not depend
//!   on the player, so the caller passes e.g. the player's
//!   `detect_subtitle_encoding_for_language` adapted to its own
//!   result/error types. The hook runs on the bounded bytes (fresh
//!   or cached) with the subtitle's declared language, before the
//!   file is published; a hook error publishes nothing. That path
//!   publishes the original bytes — the caller owns the codepage
//!   it detected. [`SubtitleFetcher::fetch_plain`], the production
//!   path with no hook, instead transcodes legacy single-byte
//!   subtitles (Windows-1256 Arabic, Windows-1252 Western) to
//!   UTF-8 before publishing, so the file handed to the player
//!   needs no `sub-codepage` guesswork; BOM/valid-UTF-8/UTF-16
//!   bytes are published byte-identical, and a legacy cache entry
//!   from before this transcoding is repaired in place on hit.
//!   The addon's declared encoding (`SubEncoding`, carried on
//!   [`ResolvedSubtitle::encoding`]) is authoritative there: a
//!   declared CP1256/CP1252 picks the table even when the
//!   language is `und` and the bytes are too sparse to guess,
//!   and any other declared legacy codepage (CP1251, GB18030,
//!   …) is left byte-identical for the player's declared-
//!   encoding forwarding instead of being forced through a
//!   wrong table and published as confident mojibake.
//!
//! Cleanup: [`SubtitleFetcher::prune`] removes expired entries,
//! evicts LRU entries over the total bound, and sweeps stale temp
//! files from crashed fetches; [`SubtitleFetcher::clear`] and
//! [`SubtitleFetcher::remove`] delete on demand. Only files this
//! module named are ever touched.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use lighthouse_addon::{
    class_for_addon_supplied_url, validate_addon_supplied_url, validate_egress_url_str, TrustClass,
};
use thiserror::Error;
use url::Url;

use crate::image_cache::sha256_hex;
use crate::service::redact_text;
use crate::ResolvedSubtitle;

/// Hard ceiling for one subtitle file. Matches the player's
/// `MAX_SUBTITLE_BYTES`; a config may lower it, never raise it.
pub const MAX_SUBTITLE_FETCH_BYTES: u64 = 8 * 1024 * 1024;
/// Longest fetch timeout a config may ask for. The hardened client's
/// own request timeout is 15 s, so a larger budget could never be
/// honored; asking for one is a config error, not a silent clamp.
pub const MAX_SUBTITLE_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

const FORMATS: [SubtitleFormat; 4] = [
    SubtitleFormat::Srt,
    SubtitleFormat::Vtt,
    SubtitleFormat::Ass,
    SubtitleFormat::Ssa,
];
/// Temp files older than this are crash leftovers; a live fetch is
/// bounded by [`MAX_SUBTITLE_FETCH_TIMEOUT`], so an hour is generous.
const STALE_TEMP_AGE: Duration = Duration::from_secs(60 * 60);
const TEMP_PREFIX: &str = ".tmp-subtitle-";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubtitleFetchConfig {
    /// Largest single subtitle accepted (default 8 MiB, the ceiling).
    pub max_bytes: u64,
    /// Total bytes the cache directory may hold (default 64 MiB).
    pub max_total_bytes: u64,
    /// Entries older than this (by last use) are expired and
    /// refetched (default 24 h; the file content is stable even
    /// though the signed URL that produced it is not).
    pub ttl: Duration,
    /// Whole-fetch deadline, queueing excluded — there is no queue
    /// here (default 15 s, the ceiling).
    pub timeout: Duration,
}

impl Default for SubtitleFetchConfig {
    fn default() -> Self {
        Self {
            max_bytes: MAX_SUBTITLE_FETCH_BYTES,
            max_total_bytes: 64 * 1024 * 1024,
            ttl: Duration::from_secs(24 * 60 * 60),
            timeout: MAX_SUBTITLE_FETCH_TIMEOUT,
        }
    }
}

impl SubtitleFetchConfig {
    fn validate(&self) -> Result<(), SubtitleFetchError<std::convert::Infallible>> {
        let invalid = |msg: &str| SubtitleFetchError::InvalidConfig(msg.to_owned());
        if self.max_bytes == 0 {
            return Err(invalid("per-file cap must be non-zero"));
        }
        if self.max_bytes > MAX_SUBTITLE_FETCH_BYTES {
            return Err(invalid("per-file cap exceeds the 8 MiB subtitle ceiling"));
        }
        if self.max_total_bytes < self.max_bytes {
            return Err(invalid("total bound must hold at least one max-size file"));
        }
        if self.timeout.is_zero() || self.timeout > MAX_SUBTITLE_FETCH_TIMEOUT {
            return Err(invalid("timeout must be within (0, 15s]"));
        }
        Ok(())
    }
}

/// Subtitle container format, as named by the cached file's
/// extension (what the player's demuxer selection keys on).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubtitleFormat {
    Srt,
    Vtt,
    Ass,
    Ssa,
}

impl SubtitleFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Srt => "srt",
            Self::Vtt => "vtt",
            Self::Ass => "ass",
            Self::Ssa => "ssa",
        }
    }

    fn from_extension(ext: &str) -> Option<Self> {
        FORMATS
            .into_iter()
            .find(|f| f.extension().eq_ignore_ascii_case(ext))
    }
}

/// Why a subtitle fetch failed. `H` is the encoding hook's error
/// type. No variant ever carries the subtitle URL (it may be signed).
#[derive(Debug, Error)]
pub enum SubtitleFetchError<H> {
    /// Refused by the egress policy before (or, for a redirect
    /// target, after) any request. Message is redacted.
    #[error("subtitle URL refused by network policy: {0}")]
    Egress(String),
    #[error("subtitle request failed: {0}")]
    Network(String),
    #[error("subtitle server returned HTTP {0}")]
    HttpStatus(u16),
    #[error("subtitle exceeds the {limit}-byte cap")]
    TooLarge { limit: u64 },
    #[error("subtitle response was empty")]
    Empty,
    #[error("unsupported subtitle content type: {0}")]
    UnsupportedContentType(String),
    /// Body is not a recognizable subtitle (HTML error page, JSON,
    /// archive, unknown binary, …).
    #[error("response is not a recognizable subtitle file")]
    UnsupportedFormat,
    #[error("subtitle fetch timed out")]
    Timeout,
    /// The caller's encoding-detection hook refused the bytes;
    /// nothing was published.
    #[error("subtitle encoding detection failed: {0}")]
    Encoding(H),
    #[error("invalid subtitle fetch configuration: {0}")]
    InvalidConfig(String),
    #[error("subtitle cache io error: {0}")]
    Io(#[from] std::io::Error),
}

impl<H> SubtitleFetchError<H> {
    fn map_hook<J>(self) -> SubtitleFetchError<J> {
        match self {
            Self::Egress(m) => SubtitleFetchError::Egress(m),
            Self::Network(m) => SubtitleFetchError::Network(m),
            Self::HttpStatus(s) => SubtitleFetchError::HttpStatus(s),
            Self::TooLarge { limit } => SubtitleFetchError::TooLarge { limit },
            Self::Empty => SubtitleFetchError::Empty,
            Self::UnsupportedContentType(m) => SubtitleFetchError::UnsupportedContentType(m),
            Self::UnsupportedFormat => SubtitleFetchError::UnsupportedFormat,
            Self::Timeout => SubtitleFetchError::Timeout,
            // The only producer of `Encoding` is the hook itself,
            // whose error type is already `H`; this conversion is
            // only applied to hook-free (Infallible) errors.
            Self::Encoding(_) => unreachable!("hook-free error has no hook payload"),
            Self::InvalidConfig(m) => SubtitleFetchError::InvalidConfig(m),
            Self::Io(e) => SubtitleFetchError::Io(e),
        }
    }
}

/// A subtitle on local disk, ready to hand to the player.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedSubtitle<E> {
    /// Cache file path (hashed name, format extension).
    pub path: PathBuf,
    pub format: SubtitleFormat,
    /// Exact byte length of the cached file.
    pub bytes_len: u64,
    /// Declared language from resolution (`und` if unknown).
    pub lang: String,
    /// Whatever the encoding hook returned for these bytes
    /// (e.g. the player's `SubtitleEncoding`, or `()` via
    /// [`SubtitleFetcher::fetch_plain`]).
    pub encoding: E,
    /// `true` when served from cache without a request.
    pub from_cache: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SubtitleCacheStats {
    pub files: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SubtitlePruneReport {
    pub removed_expired: usize,
    pub removed_evicted: usize,
    pub removed_stale_temps: usize,
    pub stats: SubtitleCacheStats,
}

// ---- transport seam -------------------------------------------------------
//
// Private on purpose: the only production transport builds the
// hardened egress client internally. Tests substitute a mock; no
// public constructor accepts a transport or client, so the egress
// policy cannot be bypassed by construction. The core still
// re-validates everything the transport returns (final URL, status,
// content type, length, chunk sum), so even a lying transport
// cannot get an oversized or off-policy body published.

struct TransportRequest {
    url: Url,
    class: TrustClass,
    confirmed_local_base: Option<Url>,
    max_bytes: u64,
}

struct TransportResponse {
    status: u16,
    final_url: Url,
    content_type: Option<String>,
    content_length: Option<u64>,
    /// Body chunks, already cap-bounded by the production transport
    /// while streaming; re-checked by the core.
    chunks: Vec<Vec<u8>>,
}

enum TransportError {
    Egress(String),
    Network(String),
    TooLarge { limit: u64 },
    UnsupportedContentType(String),
}

type TransportFuture<'a> =
    Pin<Box<dyn Future<Output = Result<TransportResponse, TransportError>> + Send + 'a>>;

trait SubtitleTransport: Send + Sync {
    fn get<'a>(&'a self, request: TransportRequest) -> TransportFuture<'a>;
}

/// Re-validate a redirect-final subtitle URL under the class the
/// *initial* URL earned (T16-4): a public initial URL may not land
/// on the confirmed-local origin just because the resolving addon
/// has one — the grant is inherited only by same-origin initial
/// URLs, never acquired via redirect. (The client's per-hop
/// redirect policy already enforces this; this is the
/// defense-in-depth re-check, and it must not be weaker.)
fn validate_final_subtitle_url(
    final_url: &Url,
    class: TrustClass,
    confirmed_local_base: Option<&Url>,
) -> Result<(), lighthouse_addon::EgressError> {
    match class {
        TrustClass::Public => validate_egress_url_str(final_url.as_str(), TrustClass::Public),
        TrustClass::ConfirmedLocal => {
            validate_addon_supplied_url(final_url.as_str(), confirmed_local_base)
        }
    }
    .map(|_| ())
}

/// Production transport: hardened client per fetch, scoped to the
/// trust class (and confirmed-local base) the core derived. A fresh
/// client per subtitle fetch is deliberate — fetches are rare
/// (one per chosen subtitle), and it keeps the grant scoping exact
/// instead of caching clients keyed by origin.
struct ReqwestTransport;

impl SubtitleTransport for ReqwestTransport {
    fn get<'a>(&'a self, mut request: TransportRequest) -> TransportFuture<'a> {
        Box::pin(async move {
            // OpenSubtitles.com names the file only when it is wanted.
            if let Some(address) = crate::official::subtitle_address(&request.url).await {
                request.url =
                    address.map_err(|e| TransportError::Network(redact_text(&e.to_string())))?;
                request.class = class_for_addon_supplied_url(
                    &request.url,
                    request.confirmed_local_base.as_ref(),
                );
            }
            let client = match (&request.confirmed_local_base, request.class) {
                (Some(base), TrustClass::ConfirmedLocal) => {
                    lighthouse_addon::build_client_for_base(base, request.class)
                }
                _ => lighthouse_addon::build_client_for(request.class),
            }
            .map_err(|e| TransportError::Network(redact_text(&e.to_string())))?;
            let mut response = client
                .get(request.url)
                .map_err(|e| TransportError::Egress(redact_text(&e.to_string())))?
                .send()
                .await
                .map_err(|e| TransportError::Network(redact_text(&e.to_string())))?;
            let status = response.status().as_u16();
            let final_url = response.url().clone();
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let content_length = response.content_length();
            if !(200..300).contains(&status) {
                // Core maps the status; don't stream an error body.
                return Ok(TransportResponse {
                    status,
                    final_url,
                    content_type,
                    content_length,
                    chunks: Vec::new(),
                });
            }
            // Re-validate the redirect target before streaming its
            // body (the client's redirect policy already did; this
            // is defense in depth, and the core repeats it).
            validate_final_subtitle_url(
                &final_url,
                request.class,
                request.confirmed_local_base.as_ref(),
            )
            .map_err(|e| TransportError::Egress(redact_text(&e.to_string())))?;
            if let Some(ct) = &content_type {
                check_content_type(ct)?;
            }
            if content_length.is_some_and(|len| len > request.max_bytes) {
                return Err(TransportError::TooLarge {
                    limit: request.max_bytes,
                });
            }
            let mut chunks: Vec<Vec<u8>> = Vec::new();
            let mut total: u64 = 0;
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|e| TransportError::Network(redact_text(&e.to_string())))?
            {
                total = total.saturating_add(chunk.len() as u64);
                if total > request.max_bytes {
                    return Err(TransportError::TooLarge {
                        limit: request.max_bytes,
                    });
                }
                chunks.push(chunk.to_vec());
            }
            Ok(TransportResponse {
                status,
                final_url,
                content_type,
                content_length,
                chunks,
            })
        })
    }
}

// ---- fetcher --------------------------------------------------------------

pub struct SubtitleFetcher {
    dir: PathBuf,
    config: SubtitleFetchConfig,
    transport: Arc<dyn SubtitleTransport>,
}

impl std::fmt::Debug for SubtitleFetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubtitleFetcher")
            .field("dir", &self.dir)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl SubtitleFetcher {
    /// Fetcher caching in `dir` (created if needed), default limits,
    /// hardened egress client built internally per fetch.
    pub fn new(
        dir: impl AsRef<Path>,
    ) -> Result<Self, SubtitleFetchError<std::convert::Infallible>> {
        Self::with_config(dir, SubtitleFetchConfig::default())
    }

    pub fn with_config(
        dir: impl AsRef<Path>,
        config: SubtitleFetchConfig,
    ) -> Result<Self, SubtitleFetchError<std::convert::Infallible>> {
        Self::from_parts(dir, config, Arc::new(ReqwestTransport))
    }

    fn from_parts(
        dir: impl AsRef<Path>,
        config: SubtitleFetchConfig,
        transport: Arc<dyn SubtitleTransport>,
    ) -> Result<Self, SubtitleFetchError<std::convert::Infallible>> {
        config.validate()?;
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            config,
            transport,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn config(&self) -> SubtitleFetchConfig {
        self.config
    }

    /// Fetch `subtitle` to a cache file, running `detect_encoding`
    /// on the bounded bytes with the declared language (`None` when
    /// `und`/blank) before publishing. `confirmed_local_base` is the
    /// resolving addon's base when it is a confirmed-local addon
    /// (see `StreamResolution::confirmed_local_base_for`); pass
    /// `None` for public addons — a same-origin local subtitle then
    /// refuses, which is the safe failure.
    pub async fn fetch<E, H>(
        &self,
        subtitle: &ResolvedSubtitle,
        confirmed_local_base: Option<&Url>,
        detect_encoding: impl FnOnce(&[u8], Option<&str>) -> Result<E, H>,
    ) -> Result<FetchedSubtitle<E>, SubtitleFetchError<H>> {
        self.fetch_inner(subtitle, confirmed_local_base, detect_encoding, false)
            .await
    }

    /// `transcode_legacy` is the [`Self::fetch_plain`] mode:
    /// legacy single-byte bytes become UTF-8 on disk (see
    /// [`transcode_legacy_to_utf8`]). The hook still sees the
    /// original bytes either way; with `fetch` the file keeps
    /// them too, so the caller's detected codepage stays true.
    async fn fetch_inner<E, H>(
        &self,
        subtitle: &ResolvedSubtitle,
        confirmed_local_base: Option<&Url>,
        detect_encoding: impl FnOnce(&[u8], Option<&str>) -> Result<E, H>,
        transcode_legacy: bool,
    ) -> Result<FetchedSubtitle<E>, SubtitleFetchError<H>> {
        // Egress first, before cache lookup or any request: a URL
        // that no longer passes policy must not be served from
        // cache either.
        let url = validate_addon_supplied_url(subtitle.url.as_str(), confirmed_local_base)
            .map_err(|e| SubtitleFetchError::Egress(redact_text(&e.to_string())))?;
        let language = declared_language(&subtitle.lang);
        let declared = subtitle.encoding.as_deref();
        let stem = cache_stem(subtitle);

        // Cache lookup. Re-sniff cached bytes under the same
        // content criteria that publish requires: a planted/corrupt
        // entry under our hashed name is never handed to the player
        // on trust. Nothing is deleted here — an entry (expired or
        // corrupt) is only replaced once a refetch succeeds, so a
        // transient failure cannot lose a working subtitle. An
        // expired-but-valid entry is kept as a stale fallback.
        let mut stale: Option<(CachedEntry, Vec<u8>)> = None;
        if let Some(cached) = self.cached_entry(&stem) {
            let valid_bytes = read_bounded(&cached.path, self.config.max_bytes)
                .ok()
                .flatten()
                .filter(|bytes| {
                    !bytes.is_empty()
                        && detect_format_content(bytes) == ContentVerdict::Format(cached.format)
                });
            if let Some(bytes) = valid_bytes {
                if !cached.expired {
                    let encoding =
                        detect_encoding(&bytes, language).map_err(SubtitleFetchError::Encoding)?;
                    // Repair a legacy (pre-transcode) cache entry
                    // in place; a hook refusal above leaves it
                    // untouched.
                    let bytes_len = self
                        .repair_cached(&cached, &bytes, language, declared, transcode_legacy, false)
                        .map_err(SubtitleFetchError::map_hook::<H>)?;
                    touch(&cached.path);
                    return Ok(FetchedSubtitle {
                        bytes_len,
                        path: cached.path,
                        format: cached.format,
                        lang: subtitle.lang.clone(),
                        encoding,
                        from_cache: true,
                    });
                }
                stale = Some((cached, bytes));
            }
        }

        let (body, format) = match self.download(&url, confirmed_local_base).await {
            Ok(downloaded) => downloaded,
            Err(error) => {
                // Stale-if-error: serve the expired copy rather
                // than failing playback on a transient refetch
                // failure. No touch: it stays expired, so the next
                // fetch retries the refetch instead of extending
                // the stale copy's life.
                if let Some((cached, bytes)) = stale {
                    let encoding =
                        detect_encoding(&bytes, language).map_err(SubtitleFetchError::Encoding)?;
                    // Transcode the stale copy too (local work, no
                    // network), preserving its expired mtime so
                    // the next fetch still retries the refetch.
                    let bytes_len = self
                        .repair_cached(&cached, &bytes, language, declared, transcode_legacy, true)
                        .map_err(SubtitleFetchError::map_hook::<H>)?;
                    return Ok(FetchedSubtitle {
                        bytes_len,
                        path: cached.path,
                        format: cached.format,
                        lang: subtitle.lang.clone(),
                        encoding,
                        from_cache: true,
                    });
                }
                return Err(error.map_hook::<H>());
            }
        };
        // Encoding hook before publish: its refusal leaves no file.
        let encoding = detect_encoding(&body, language).map_err(SubtitleFetchError::Encoding)?;
        // `fetch_plain` publishes UTF-8 (legacy transcoded, bounded
        // by the same per-file cap); `fetch` publishes the
        // original bytes for the caller's codepage.
        let publish = if transcode_legacy {
            transcode_legacy_to_utf8(&body, language, declared, self.config.max_bytes)
                .map_err(SubtitleFetchError::map_hook::<H>)?
        } else {
            std::borrow::Cow::Borrowed(body.as_slice())
        };
        let publish_len = publish.len() as u64;

        let final_path = self.dir.join(format!("{stem}.{}", format.extension()));
        write_atomically(&self.dir, &final_path, &publish)
            .map_err(SubtitleFetchError::map_hook::<H>)?;
        // Same stem under another extension is a stale format guess
        // for this URL; only the just-published file stays.
        for other in FORMATS.iter().filter(|f| **f != format) {
            let _ = std::fs::remove_file(self.dir.join(format!("{stem}.{}", other.extension())));
        }
        // Enforce TTL + total bound, never evicting the new file.
        self.prune_inner(Some(&final_path))
            .map_err(SubtitleFetchError::map_hook::<H>)?;
        Ok(FetchedSubtitle {
            path: final_path,
            format,
            bytes_len: publish_len,
            lang: subtitle.lang.clone(),
            encoding,
            from_cache: false,
        })
    }

    /// Download and validate a subtitle body (egress on the final
    /// URL, status, content type, size caps, content-only format
    /// sniff). Hook-free, so [`Self::fetch`] can still run the
    /// encoding hook on a stale cache copy if this fails.
    async fn download(
        &self,
        url: &Url,
        confirmed_local_base: Option<&Url>,
    ) -> Result<(Vec<u8>, SubtitleFormat), SubtitleFetchError<std::convert::Infallible>> {
        let class = class_for_addon_supplied_url(url, confirmed_local_base);
        let request = TransportRequest {
            url: url.clone(),
            class,
            confirmed_local_base: confirmed_local_base.cloned(),
            max_bytes: self.config.max_bytes,
        };
        let response = tokio::time::timeout(self.config.timeout, self.transport.get(request))
            .await
            .map_err(|_| SubtitleFetchError::Timeout)?
            // Redact again at this boundary: transport messages are
            // already redacted in production, but nothing crosses
            // into a public error unredacted (signed URLs).
            .map_err(|e| match e {
                TransportError::Egress(m) => SubtitleFetchError::Egress(redact_text(&m)),
                TransportError::Network(m) => SubtitleFetchError::Network(redact_text(&m)),
                TransportError::TooLarge { limit } => SubtitleFetchError::TooLarge { limit },
                TransportError::UnsupportedContentType(m) => {
                    SubtitleFetchError::UnsupportedContentType(redact_text(&m))
                }
            })?;

        if !(200..300).contains(&response.status) {
            return Err(SubtitleFetchError::HttpStatus(response.status));
        }
        // Redirect target re-validated under the initial URL's
        // class (T16-4), even though the production client's
        // redirect policy already enforced it hop by hop.
        validate_final_subtitle_url(&response.final_url, class, confirmed_local_base)
            .map_err(|e| SubtitleFetchError::Egress(redact_text(&e.to_string())))?;
        if let Some(ct) = &response.content_type {
            check_content_type(ct).map_err(|e| match e {
                TransportError::UnsupportedContentType(m) => {
                    SubtitleFetchError::UnsupportedContentType(m)
                }
                _ => unreachable!("check_content_type only refuses content types"),
            })?;
        }
        if response
            .content_length
            .is_some_and(|len| len > self.config.max_bytes)
        {
            return Err(SubtitleFetchError::TooLarge {
                limit: self.config.max_bytes,
            });
        }
        let mut body: Vec<u8> = Vec::new();
        for chunk in &response.chunks {
            if body.len() as u64 + chunk.len() as u64 > self.config.max_bytes {
                return Err(SubtitleFetchError::TooLarge {
                    limit: self.config.max_bytes,
                });
            }
            body.extend_from_slice(chunk);
        }
        if body.is_empty() {
            return Err(SubtitleFetchError::Empty);
        }
        // Content verdict only: neither the initial URL's nor the
        // redirect-final URL's extension (nor the content type)
        // vouches for signature-less bytes.
        let format = detect_format(&body).ok_or(SubtitleFetchError::UnsupportedFormat)?;
        Ok((body, format))
    }

    /// [`Self::fetch`] without an encoding hook (`encoding: ()`),
    /// transcoding legacy single-byte subtitles (Windows-1256
    /// Arabic, Windows-1252 Western) to UTF-8 before publishing
    /// so the player needs no codepage detection of its own.
    /// This is the production path; the declared language and
    /// declared encoding (`SubEncoding`) on `subtitle` are the
    /// transcoding hints, so callers need no extra wiring — and
    /// must not also set a legacy `sub-codepage` for the
    /// returned file, which is UTF-8 (or byte-identical
    /// BOM/UTF-16, or a still-legacy file whose declared
    /// codepage is neither cp1256 nor cp1252 and which the
    /// player's declared-encoding forwarding owns).
    pub async fn fetch_plain(
        &self,
        subtitle: &ResolvedSubtitle,
        confirmed_local_base: Option<&Url>,
    ) -> Result<FetchedSubtitle<()>, SubtitleFetchError<std::convert::Infallible>> {
        self.fetch_inner(subtitle, confirmed_local_base, |_, _| Ok(()), true)
            .await
    }

    /// In `fetch_plain` mode, rewrite a legacy cache entry as
    /// UTF-8 in place (atomic publish over the same path) and
    /// return the on-disk length. Unicode entries and hook mode
    /// are untouched. `preserve_mtime` restores the entry's
    /// modification time after the rewrite, so an expired entry
    /// served stale stays expired.
    fn repair_cached(
        &self,
        cached: &CachedEntry,
        bytes: &[u8],
        language: Option<&str>,
        declared: Option<&str>,
        transcode_legacy: bool,
        preserve_mtime: bool,
    ) -> Result<u64, SubtitleFetchError<std::convert::Infallible>> {
        if !transcode_legacy {
            return Ok(bytes.len() as u64);
        }
        match transcode_legacy_to_utf8(bytes, language, declared, self.config.max_bytes)? {
            std::borrow::Cow::Borrowed(_) => Ok(bytes.len() as u64),
            std::borrow::Cow::Owned(utf8) => {
                let len = utf8.len() as u64;
                write_atomically(&self.dir, &cached.path, &utf8)?;
                if preserve_mtime {
                    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&cached.path) {
                        let _ = file.set_modified(cached.modified);
                    }
                }
                Ok(len)
            }
        }
    }

    /// Fresh cached file for `subtitle`'s URL, if present. Does not
    /// run egress or encoding checks — prefer [`Self::fetch`], which
    /// re-validates both; this is for UI state ("already downloaded").
    pub fn cached_path(&self, subtitle: &ResolvedSubtitle) -> Option<PathBuf> {
        let stem = cache_stem(subtitle);
        // Looking must not delete an expired entry: it is the
        // stale fallback until a refetch succeeds (or prune runs).
        self.cached_entry(&stem)
            .filter(|c| !c.expired)
            .map(|c| c.path)
    }

    /// Delete the cached file(s) for one subtitle URL. Returns how
    /// many files were removed.
    pub fn remove(
        &self,
        subtitle: &ResolvedSubtitle,
    ) -> Result<usize, SubtitleFetchError<std::convert::Infallible>> {
        let stem = cache_stem(subtitle);
        let mut removed = 0;
        for format in FORMATS {
            let path = self.dir.join(format!("{stem}.{}", format.extension()));
            match std::fs::remove_file(&path) {
                Ok(()) => removed += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(removed)
    }

    /// Remove expired entries, evict LRU entries over the total
    /// bound, and sweep stale temp files. Foreign files and fresh
    /// temps (a fetch in flight elsewhere) are left alone.
    pub fn prune(
        &self,
    ) -> Result<SubtitlePruneReport, SubtitleFetchError<std::convert::Infallible>> {
        self.prune_inner(None)
    }

    pub fn stats(
        &self,
    ) -> Result<SubtitleCacheStats, SubtitleFetchError<std::convert::Infallible>> {
        let entries = self.entries()?;
        Ok(SubtitleCacheStats {
            files: entries.len(),
            total_bytes: entries.iter().map(|e| e.size).sum(),
        })
    }

    /// Delete every cached subtitle and temp file of ours.
    pub fn clear(&self) -> Result<usize, SubtitleFetchError<std::convert::Infallible>> {
        let mut removed = 0;
        for entry in self.entries()? {
            std::fs::remove_file(&entry.path)?;
            removed += 1;
        }
        for tmp in self.temp_files()? {
            std::fs::remove_file(&tmp)?;
            removed += 1;
        }
        Ok(removed)
    }

    /// Cached entry for `stem`, fresh preferred over expired.
    /// Expired entries are reported, never deleted here: deletion
    /// before a successful refetch would lose a working subtitle
    /// to a transient failure (prune is what expires entries).
    fn cached_entry(&self, stem: &str) -> Option<CachedEntry> {
        let mut expired_entry = None;
        for format in FORMATS {
            let path = self.dir.join(format!("{stem}.{}", format.extension()));
            // symlink_metadata: a planted symlink under our name must
            // not hand the player a file outside the cache. Removing
            // the link itself never touches its target.
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_file() {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            let entry = CachedEntry {
                expired: self.is_expired(&meta),
                modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                path,
                format,
            };
            if !entry.expired {
                return Some(entry);
            }
            expired_entry.get_or_insert(entry);
        }
        expired_entry
    }

    fn is_expired(&self, meta: &std::fs::Metadata) -> bool {
        match meta.modified() {
            Ok(modified) => modified.elapsed().is_ok_and(|age| age >= self.config.ttl),
            Err(_) => true,
        }
    }

    fn entries(&self) -> Result<Vec<CacheEntry>, SubtitleFetchError<std::convert::Infallible>> {
        let mut entries = Vec::new();
        for item in std::fs::read_dir(&self.dir)? {
            let item = item?;
            let path = item.path();
            if !is_our_cache_name(&path) {
                continue;
            }
            let meta = std::fs::symlink_metadata(&path)?;
            if !meta.file_type().is_file() {
                continue; // symlink/other: not counted, not followed
            }
            entries.push(CacheEntry {
                expired: self.is_expired(&meta),
                size: meta.len(),
                modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                path,
            });
        }
        Ok(entries)
    }

    fn temp_files(&self) -> Result<Vec<PathBuf>, SubtitleFetchError<std::convert::Infallible>> {
        let mut temps = Vec::new();
        for item in std::fs::read_dir(&self.dir)? {
            let path = item?.path();
            let is_temp = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(TEMP_PREFIX));
            if is_temp {
                temps.push(path);
            }
        }
        Ok(temps)
    }

    fn prune_inner(
        &self,
        keep: Option<&Path>,
    ) -> Result<SubtitlePruneReport, SubtitleFetchError<std::convert::Infallible>> {
        let mut report = SubtitlePruneReport::default();
        for tmp in self.temp_files()? {
            let stale = std::fs::symlink_metadata(&tmp)
                .and_then(|m| m.modified())
                .is_ok_and(|m| m.elapsed().is_ok_and(|age| age >= STALE_TEMP_AGE));
            if stale && std::fs::remove_file(&tmp).is_ok() {
                report.removed_stale_temps += 1;
            }
        }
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
            live.sort_by_key(|e| e.modified); // LRU first
            let mut remaining = Vec::with_capacity(live.len());
            for entry in live {
                if total > self.config.max_total_bytes && Some(entry.path.as_path()) != keep {
                    std::fs::remove_file(&entry.path)?;
                    total -= entry.size;
                    report.removed_evicted += 1;
                } else {
                    remaining.push(entry);
                }
            }
            live = remaining;
        }
        report.stats = SubtitleCacheStats {
            files: live.len(),
            total_bytes: live.iter().map(|e| e.size).sum(),
        };
        Ok(report)
    }
}

struct CachedEntry {
    path: PathBuf,
    format: SubtitleFormat,
    expired: bool,
    modified: SystemTime,
}

struct CacheEntry {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
    expired: bool,
}

/// Cache filename stem for one subtitle: SHA-256 over the URL
/// *and* the hints that decide how `fetch_plain` transcodes it
/// (language + declared encoding class). The same URL offered
/// under two rows — e.g. `und`/undeclared and `ara`/`CP1256`,
/// which resolution dedup keeps apart because the language
/// differs — must not share a file: the hintless fetch's
/// heuristic transcode (published as valid UTF-8 mojibake)
/// would otherwise poison the declared row's cache hit, and
/// no later repair can undo a wrong-table transcode. Entries
/// written under the pre-hint URL-only stem are simply
/// orphaned until prune expires them.
fn cache_stem(subtitle: &ResolvedSubtitle) -> String {
    let hint = match declared_encoding(subtitle.encoding.as_deref()) {
        DeclaredEncoding::Transcode(LegacyCodepage::Windows1256) => "cp1256".to_owned(),
        DeclaredEncoding::Transcode(LegacyCodepage::Windows1252) => "cp1252".to_owned(),
        DeclaredEncoding::LeaveLegacy => {
            format!(
                "leave:{}",
                normalize_declared_name(subtitle.encoding.as_deref())
            )
        }
        DeclaredEncoding::Undeclared => String::new(),
    };
    sha256_hex(
        format!(
            "{}\0{}\0{hint}",
            subtitle.url.as_str(),
            subtitle.lang.trim().to_ascii_lowercase()
        )
        .as_bytes(),
    )
}

/// What the addon's declared encoding (`SubEncoding`) instructs
/// the transcoder to do with legacy (non-Unicode) bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeclaredEncoding {
    /// Declared cp1256/cp1252 (any spelling): transcode with
    /// that table, outranking language and byte heuristic.
    Transcode(LegacyCodepage),
    /// Declared some other encoding: publish byte-identical.
    /// The player's declared-encoding forwarding names the
    /// real codepage (CP1251/CP1255/GB18030/…) at add time;
    /// forcing these bytes through cp1256/cp1252 here would
    /// destroy them. An unrecognized declared name lands here
    /// too — byte-identical plus player-side detection beats
    /// a guessed transcode.
    LeaveLegacy,
    /// Nothing usable declared (absent, `Unknown|0`, `auto`,
    /// or a Unicode claim the legacy bytes contradict — a
    /// mislabelled `UTF-8`/`ASCII`): language + heuristic
    /// decide, exactly as before declared forwarding existed.
    Undeclared,
}

/// `SubEncoding` name normalized for comparison: trimmed,
/// lowercased, separators dropped (`Windows-1256`, `CP1256`
/// and `1256` are one declaration; `Unknown|0` is `unknown0`).
fn normalize_declared_name(declared: Option<&str>) -> String {
    declared
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| !matches!(c, '-' | '_' | ' ' | '|' | '.'))
        .collect()
}

fn declared_encoding(declared: Option<&str>) -> DeclaredEncoding {
    let name = normalize_declared_name(declared);
    match name.as_str() {
        "" | "auto" | "utf8" | "ascii" | "usascii" | "utf16" | "utf16le" | "utf16be" | "utf32"
        | "utf32le" | "utf32be" => DeclaredEncoding::Undeclared,
        "cp1256" | "windows1256" | "1256" | "ms1256" => {
            DeclaredEncoding::Transcode(LegacyCodepage::Windows1256)
        }
        // `latin1`/`iso88591` spellings are cp1252 in practice
        // (and in the player's codepage table).
        "cp1252" | "windows1252" | "1252" | "ms1252" | "latin1" | "iso88591" => {
            DeclaredEncoding::Transcode(LegacyCodepage::Windows1252)
        }
        _ if name.starts_with("unknown") => DeclaredEncoding::Undeclared,
        _ => DeclaredEncoding::LeaveLegacy,
    }
}

/// Legacy single-byte codepages this module transcodes to UTF-8.
/// Deliberately only the two the player's detector auto-detects
/// (cp1256 Arabic, cp1252 Western): cp1250/cp1251 and other
/// scripts are manual-override territory there, and guessing
/// them here would corrupt files mpv's `auto` might have read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LegacyCodepage {
    Windows1256,
    Windows1252,
}

/// Transcode a legacy single-byte subtitle to UTF-8, or borrow
/// the bytes unchanged when they are already Unicode or their
/// encoding is not confidently cp1256/cp1252.
///
/// Mirrors the player's detector (`lighthouse-player` encoding.rs —
/// this crate must not depend on the player, so the logic is
/// replicated, not called): BOM first, UTF-16 NUL parity, strict
/// UTF-8 validity (Unicode bytes stand whatever was declared —
/// a declared CP1256 over already-UTF-8 bytes must not
/// double-decode), then the addon's declared encoding
/// (`declared`, authoritative for legacy bytes: CP1256/CP1252
/// picks the table, any other declared codepage is left
/// byte-identical for player-side forwarding), and only when
/// nothing usable was declared the cp1256/cp1252 byte heuristic
/// with the declared language as the decisive hint for
/// Arabic-script languages. Two deliberate differences: the heuristic scans
/// the whole bounded body instead of a 64 KiB sample (a large
/// ASS header must not hide Arabic dialogue), and an
/// undecidable legacy file is left byte-identical (mpv `auto`)
/// rather than assigned a guessed codepage. Declared languages
/// whose legacy encoding is neither cp1256 nor cp1252 (Cyrillic,
/// Hebrew, Greek, Thai, Turkish, CJK, …) are likewise left
/// alone instead of being forced through a wrong table.
///
/// Bounded: `bytes` is already capped by the fetch, and the
/// UTF-8 expansion is refused (`TooLarge`) past `max_bytes`
/// rather than published over the per-file cap.
fn transcode_legacy_to_utf8<'a>(
    bytes: &'a [u8],
    language: Option<&str>,
    declared: Option<&str>,
    max_bytes: u64,
) -> Result<std::borrow::Cow<'a, [u8]>, SubtitleFetchError<std::convert::Infallible>> {
    // BOMs are unambiguous Unicode (UTF-32 before UTF-16: the
    // LE BOMs share a prefix). Publish byte-identical.
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF])
        || bytes.starts_with(&[0xFF, 0xFE, 0x00, 0x00])
        || bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
        || bytes.starts_with(&[0xFF, 0xFE])
        || bytes.starts_with(&[0xFE, 0xFF])
    {
        return Ok(std::borrow::Cow::Borrowed(bytes));
    }
    // UTF-16 without BOM: NULs concentrated on one parity in
    // mostly-ASCII markup/timestamps. Checked before UTF-8
    // validity and the legacy heuristic — Arabic UTF-16 is
    // invalid UTF-8 and must not be read as cp1256.
    if bytes.len() >= 100 {
        let sample = &bytes[..bytes.len().min(4096)];
        let even_nuls = sample.iter().step_by(2).filter(|b| **b == 0).count();
        let odd_nuls = sample
            .iter()
            .skip(1)
            .step_by(2)
            .filter(|b| **b == 0)
            .count();
        let pairs = sample.len() / 2;
        if (odd_nuls * 4 > pairs && even_nuls == 0) || (even_nuls * 4 > pairs && odd_nuls == 0) {
            return Ok(std::borrow::Cow::Borrowed(bytes));
        }
    }
    // Valid UTF-8 (including pure ASCII) is never touched.
    if std::str::from_utf8(bytes).is_ok() {
        return Ok(std::borrow::Cow::Borrowed(bytes));
    }

    // Legacy single-byte. The addon's declared encoding is
    // authoritative: it knows its file, and the cases it
    // rescues are exactly the ones bytes+language cannot —
    // sparse Arabic under `und`, dense Cyrillic the heuristic
    // would read as Arabic. Only an absent/`Unknown`/Unicode
    // declaration falls through to language + heuristic.
    let codepage = match declared_encoding(declared) {
        DeclaredEncoding::Transcode(codepage) => codepage,
        DeclaredEncoding::LeaveLegacy => {
            return Ok(std::borrow::Cow::Borrowed(bytes));
        }
        DeclaredEncoding::Undeclared => {
            return transcode_undeclared_legacy(bytes, language, max_bytes);
        }
    };
    transcode_with_table(bytes, codepage, max_bytes)
}

/// Legacy bytes with no usable declared encoding: the declared
/// language, canonicalized (`ara` -> `ar`), decides the cases
/// bytes cannot; otherwise the byte heuristic does.
fn transcode_undeclared_legacy<'a>(
    bytes: &'a [u8],
    language: Option<&str>,
    max_bytes: u64,
) -> Result<std::borrow::Cow<'a, [u8]>, SubtitleFetchError<std::convert::Infallible>> {
    let primary = language
        .and_then(lighthouse_core::canonical_language_tag)
        .map(|tag| tag.primary_language().to_owned());
    let codepage = match primary.as_deref() {
        // Arabic-script languages: cp1256, even when the
        // dialogue is too sparse for the byte heuristic.
        Some("ar" | "fa" | "ur" | "ps" | "sd") => LegacyCodepage::Windows1256,
        // Legacy encoding is some other codepage (cp1251
        // Cyrillic, cp1250 Central European, cp1255 Hebrew,
        // cp1253 Greek, cp874 Thai, cp1254 Turkish, cp1258
        // Vietnamese, CJK, …): do not corrupt it with a
        // cp1256/cp1252 table.
        Some(
            "ru" | "uk" | "bg" | "sr" | "mk" | "be" | "pl" | "cs" | "sk" | "sl" | "hr" | "hu"
            | "ro" | "he" | "el" | "th" | "tr" | "vi" | "ja" | "ko" | "zh",
        ) => return Ok(std::borrow::Cow::Borrowed(bytes)),
        _ => match detect_legacy_codepage(bytes) {
            Some(codepage) => codepage,
            // Dense high bytes outside the Arabic range (e.g.
            // undeclared Cyrillic): undecidable, leave for mpv.
            None => return Ok(std::borrow::Cow::Borrowed(bytes)),
        },
    };
    transcode_with_table(bytes, codepage, max_bytes)
}

/// Expand legacy single-byte `bytes` to UTF-8 through
/// `codepage`'s table, refusing past `max_bytes`.
fn transcode_with_table<'a>(
    bytes: &'a [u8],
    codepage: LegacyCodepage,
    max_bytes: u64,
) -> Result<std::borrow::Cow<'a, [u8]>, SubtitleFetchError<std::convert::Infallible>> {
    let table = match codepage {
        LegacyCodepage::Windows1256 => &WINDOWS_1256_HIGH,
        LegacyCodepage::Windows1252 => &WINDOWS_1252_HIGH,
    };
    let mut utf8 = String::with_capacity(bytes.len().min(max_bytes as usize));
    for &byte in bytes {
        let ch = if byte < 0x80 {
            byte as char
        } else {
            table[usize::from(byte - 0x80)]
        };
        utf8.push(ch);
        if utf8.len() as u64 > max_bytes {
            return Err(SubtitleFetchError::TooLarge { limit: max_bytes });
        }
    }
    Ok(std::borrow::Cow::Owned(utf8.into_bytes()))
}

/// cp1256-vs-cp1252 byte heuristic, as in the player's detector:
/// Arabic legacy text has high bytes as most of its *letters*
/// (ASCII timestamps/indices dilute any raw ratio), concentrated
/// in the cp1256 Arabic letter range 0xC1..=0xED; Latin legacy
/// text is mostly ASCII letters with sparse accents. `None` =
/// dense high bytes that are not Arabic-shaped: undecidable.
fn detect_legacy_codepage(bytes: &[u8]) -> Option<LegacyCodepage> {
    let mut arabic_range = 0usize;
    let mut high = 0usize;
    let mut ascii_letters = 0usize;
    for &b in bytes {
        if b >= 0x80 {
            high += 1;
            if (0xC1..=0xED).contains(&b) {
                arabic_range += 1;
            }
        } else if b.is_ascii_alphabetic() {
            ascii_letters += 1;
        }
    }
    if high == 0 {
        // Pure ASCII that failed UTF-8 cannot happen.
        return None;
    }
    let letters = ascii_letters + high;
    let high_letter_ratio = high as f64 / letters.max(1) as f64;
    if high_letter_ratio > 0.35 && arabic_range * 2 > high {
        Some(LegacyCodepage::Windows1256)
    } else if high_letter_ratio <= 0.35 {
        Some(LegacyCodepage::Windows1252)
    } else {
        None
    }
}

/// Windows-1256 mapping for bytes 0x80..=0xFF (0x00..=0x7F is ASCII).
const WINDOWS_1256_HIGH: [char; 128] = [
    '\u{20AC}', '\u{067E}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0679}', '\u{2039}', '\u{0152}', '\u{0686}', '\u{0698}', '\u{0688}',
    '\u{06AF}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{06A9}', '\u{2122}', '\u{0691}', '\u{203A}', '\u{0153}', '\u{200C}', '\u{200D}', '\u{06BA}',
    '\u{00A0}', '\u{060C}', '\u{00A2}', '\u{00A3}', '\u{00A4}', '\u{00A5}', '\u{00A6}', '\u{00A7}',
    '\u{00A8}', '\u{00A9}', '\u{06BE}', '\u{00AB}', '\u{00AC}', '\u{00AD}', '\u{00AE}', '\u{00AF}',
    '\u{00B0}', '\u{00B1}', '\u{00B2}', '\u{00B3}', '\u{00B4}', '\u{00B5}', '\u{00B6}', '\u{00B7}',
    '\u{00B8}', '\u{00B9}', '\u{061B}', '\u{00BB}', '\u{00BC}', '\u{00BD}', '\u{00BE}', '\u{061F}',
    '\u{06C1}', '\u{0621}', '\u{0622}', '\u{0623}', '\u{0624}', '\u{0625}', '\u{0626}', '\u{0627}',
    '\u{0628}', '\u{0629}', '\u{062A}', '\u{062B}', '\u{062C}', '\u{062D}', '\u{062E}', '\u{062F}',
    '\u{0630}', '\u{0631}', '\u{0632}', '\u{0633}', '\u{0634}', '\u{0635}', '\u{0636}', '\u{00D7}',
    '\u{0637}', '\u{0638}', '\u{0639}', '\u{063A}', '\u{0640}', '\u{0641}', '\u{0642}', '\u{0643}',
    '\u{00E0}', '\u{0644}', '\u{00E2}', '\u{0645}', '\u{0646}', '\u{0647}', '\u{0648}', '\u{00E7}',
    '\u{00E8}', '\u{00E9}', '\u{00EA}', '\u{00EB}', '\u{0649}', '\u{064A}', '\u{00EE}', '\u{00EF}',
    '\u{064B}', '\u{064C}', '\u{064D}', '\u{064E}', '\u{00F4}', '\u{064F}', '\u{0650}', '\u{00F7}',
    '\u{0651}', '\u{00F9}', '\u{0652}', '\u{00FB}', '\u{00FC}', '\u{200E}', '\u{200F}', '\u{06D2}',
];

/// Windows-1252 mapping for bytes 0x80..=0xFF; its five undefined bytes become U+FFFD.
const WINDOWS_1252_HIGH: [char; 128] = [
    '\u{20AC}', '\u{FFFD}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{FFFD}', '\u{017D}', '\u{FFFD}',
    '\u{FFFD}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{FFFD}', '\u{017E}', '\u{0178}',
    '\u{00A0}', '\u{00A1}', '\u{00A2}', '\u{00A3}', '\u{00A4}', '\u{00A5}', '\u{00A6}', '\u{00A7}',
    '\u{00A8}', '\u{00A9}', '\u{00AA}', '\u{00AB}', '\u{00AC}', '\u{00AD}', '\u{00AE}', '\u{00AF}',
    '\u{00B0}', '\u{00B1}', '\u{00B2}', '\u{00B3}', '\u{00B4}', '\u{00B5}', '\u{00B6}', '\u{00B7}',
    '\u{00B8}', '\u{00B9}', '\u{00BA}', '\u{00BB}', '\u{00BC}', '\u{00BD}', '\u{00BE}', '\u{00BF}',
    '\u{00C0}', '\u{00C1}', '\u{00C2}', '\u{00C3}', '\u{00C4}', '\u{00C5}', '\u{00C6}', '\u{00C7}',
    '\u{00C8}', '\u{00C9}', '\u{00CA}', '\u{00CB}', '\u{00CC}', '\u{00CD}', '\u{00CE}', '\u{00CF}',
    '\u{00D0}', '\u{00D1}', '\u{00D2}', '\u{00D3}', '\u{00D4}', '\u{00D5}', '\u{00D6}', '\u{00D7}',
    '\u{00D8}', '\u{00D9}', '\u{00DA}', '\u{00DB}', '\u{00DC}', '\u{00DD}', '\u{00DE}', '\u{00DF}',
    '\u{00E0}', '\u{00E1}', '\u{00E2}', '\u{00E3}', '\u{00E4}', '\u{00E5}', '\u{00E6}', '\u{00E7}',
    '\u{00E8}', '\u{00E9}', '\u{00EA}', '\u{00EB}', '\u{00EC}', '\u{00ED}', '\u{00EE}', '\u{00EF}',
    '\u{00F0}', '\u{00F1}', '\u{00F2}', '\u{00F3}', '\u{00F4}', '\u{00F5}', '\u{00F6}', '\u{00F7}',
    '\u{00F8}', '\u{00F9}', '\u{00FA}', '\u{00FB}', '\u{00FC}', '\u{00FD}', '\u{00FE}', '\u{00FF}',
];

fn declared_language(lang: &str) -> Option<&str> {
    let lang = lang.trim();
    if lang.is_empty() || lang.eq_ignore_ascii_case("und") {
        None
    } else {
        Some(lang)
    }
}

/// Content types a subtitle endpoint may plausibly serve. Missing
/// content type is accepted (format sniffing still applies); HTML,
/// JSON, and archives are refused here so an error page or a zip
/// bundle is never cached under a subtitle extension.
fn check_content_type(content_type: &str) -> Result<(), TransportError> {
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let allowed = (essence.starts_with("text/") && essence != "text/html")
        || matches!(
            essence.as_str(),
            "application/x-subrip"
                | "application/octet-stream"
                | "binary/octet-stream"
                | "application/x-subtitle"
        );
    if allowed {
        Ok(())
    } else {
        Err(TransportError::UnsupportedContentType(
            if essence.is_empty() {
                "<empty>".to_owned()
            } else {
                essence
            },
        ))
    }
}

/// What the bytes alone prove, without URL/content-type hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContentVerdict {
    Format(SubtitleFormat),
    /// Obvious non-subtitle (archive, HTML, JSON): hard refuse,
    /// whatever the URL claims.
    NotSubtitle,
    /// No signature either way. Refused for publish exactly as
    /// for a cache hit: extension/content-type vouching would let
    /// arbitrary binary reach the player's demuxer under a
    /// subtitle extension.
    Unknown,
}

/// Format from the content signature alone. The URL extension
/// and content type never vouch — not the initial URL's, and not
/// a redirect target's — so arbitrary binary served at a `.srt`
/// URL (or reached by cross-host redirect from one) is refused
/// instead of cached for the player's demuxer. `None` = not a
/// recognizable subtitle. Publish and cache-hit share this
/// verdict, so anything published cache-hits while fresh.
fn detect_format(body: &[u8]) -> Option<SubtitleFormat> {
    match detect_format_content(body) {
        ContentVerdict::Format(format) => Some(format),
        ContentVerdict::NotSubtitle | ContentVerdict::Unknown => None,
    }
}

fn detect_format_content(body: &[u8]) -> ContentVerdict {
    // Signature sample with BOM and NULs stripped, so UTF-16/32
    // files (timestamps interleaved with NULs) sniff like UTF-8.
    let sample: Vec<u8> = body
        .iter()
        .take(8192)
        .copied()
        .filter(|b| *b != 0)
        .collect();
    let text = strip_bom(&sample);
    let head = trim_ascii_start(text);
    if head.starts_with(b"WEBVTT") {
        return ContentVerdict::Format(SubtitleFormat::Vtt);
    }
    // Obvious non-subtitles, whatever the URL claims.
    if head.starts_with(b"PK\x03\x04")          // zip
        || head.starts_with(&[0x1f, 0x8b])      // gzip
        || head.starts_with(b"Rar!")            // rar
        || head.starts_with(b"MZ")              // PE executable
        || head.starts_with(&[0x7f, b'E', b'L', b'F']) // ELF
        || head.starts_with(b"{")               // JSON
        || head.starts_with(b"<!DOCTYPE")
        || head.starts_with(b"<!doctype")
        || head.starts_with(b"<html")
        || head.starts_with(b"<HTML")
    {
        return ContentVerdict::NotSubtitle;
    }
    // ASS vs SSA is the styles-section version; both otherwise
    // share [Script Info]/[Events]. Checked in the sample (not
    // just at the head) so leading comment lines still sniff,
    // and so SSA stays reachable now that the `.ssa` extension
    // no longer vouches for it.
    if contains(text, b"[V4+ Styles]") {
        return ContentVerdict::Format(SubtitleFormat::Ass);
    }
    if contains(text, b"[V4 Styles]") {
        return ContentVerdict::Format(SubtitleFormat::Ssa);
    }
    if contains(text, b"[Script Info]")
        || (contains(text, b"[Events]") && contains(text, b"Dialogue:"))
    {
        return ContentVerdict::Format(SubtitleFormat::Ass);
    }
    // An SRT cue timestamp range (`00:00:01,000 --> 00:00:02,000`),
    // not merely an arrow and a colon anywhere in binary noise.
    if contains_srt_timestamp_range(text) {
        return ContentVerdict::Format(SubtitleFormat::Srt);
    }
    ContentVerdict::Unknown
}

/// True when `text` holds a cue timestamp range:
/// `H:MM:SS,mmm --> H:MM:SS,mmm` (hour optional, `.` or `,`
/// before the milliseconds).
fn contains_srt_timestamp_range(text: &[u8]) -> bool {
    (0..text.len()).any(|start| {
        // Not the tail of a longer number/timestamp.
        if start > 0 && (text[start - 1].is_ascii_digit() || text[start - 1] == b':') {
            return false;
        }
        let Some(mut pos) = parse_cue_timestamp(text, start) else {
            return false;
        };
        while text.get(pos).is_some_and(|b| *b == b' ' || *b == b'\t') {
            pos += 1;
        }
        if !text[pos..].starts_with(b"-->") {
            return false;
        }
        pos += 3;
        while text.get(pos).is_some_and(|b| *b == b' ' || *b == b'\t') {
            pos += 1;
        }
        parse_cue_timestamp(text, pos).is_some()
    })
}

/// Parse `H:MM:SS,mmm` or `MM:SS,mmm` at `start`; returns the
/// offset just past the milliseconds.
fn parse_cue_timestamp(text: &[u8], start: usize) -> Option<usize> {
    fn digits(text: &[u8], pos: &mut usize, min: usize, max: usize) -> Option<u32> {
        let begin = *pos;
        let mut value: u32 = 0;
        while *pos < text.len() && *pos - begin < max && text[*pos].is_ascii_digit() {
            value = value * 10 + u32::from(text[*pos] - b'0');
            *pos += 1;
        }
        if *pos - begin < min {
            return None;
        }
        Some(value)
    }
    fn expect(text: &[u8], pos: &mut usize, byte: u8) -> Option<()> {
        if text.get(*pos) == Some(&byte) {
            *pos += 1;
            Some(())
        } else {
            None
        }
    }

    let mut pos = start;
    let first = digits(text, &mut pos, 1, 3)?;
    expect(text, &mut pos, b':')?;
    let second = digits(text, &mut pos, 2, 2)?;
    if text.get(pos) == Some(&b':') {
        // H:MM:SS,mmm — first is hours, second minutes.
        if second >= 60 {
            return None;
        }
        pos += 1;
        let seconds = digits(text, &mut pos, 2, 2)?;
        if seconds >= 60 {
            return None;
        }
    } else if first >= 60 || second >= 60 {
        // MM:SS,mmm.
        return None;
    }
    if !matches!(text.get(pos), Some(b',') | Some(b'.')) {
        return None;
    }
    pos += 1;
    digits(text, &mut pos, 3, 3)?;
    // A fourth digit means this was not a millisecond field.
    if text.get(pos).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    Some(pos)
}

fn strip_bom(bytes: &[u8]) -> &[u8] {
    for bom in [
        &[0xEF, 0xBB, 0xBF][..],
        &[0xFF, 0xFE, 0x00, 0x00][..],
        &[0x00, 0x00, 0xFE, 0xFF][..],
        &[0xFF, 0xFE][..],
        &[0xFE, 0xFF][..],
    ] {
        if let Some(rest) = bytes.strip_prefix(bom) {
            return rest;
        }
    }
    bytes
}

fn trim_ascii_start(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    &bytes[start..]
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// Our cache files are exactly `<64 lowercase hex>.<format ext>`.
fn is_our_cache_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    stem.len() == 64
        && stem
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && SubtitleFormat::from_extension(ext).is_some()
}

/// Read at most `max_bytes`; `Ok(None)` when the file is larger
/// (caller drops and refetches). Bounded even if the file grew
/// between the metadata check and the read.
fn read_bounded(
    path: &Path,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, SubtitleFetchError<std::convert::Infallible>> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Ok(None);
    }
    Ok(Some(bytes))
}

fn touch(path: &Path) {
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

/// Atomic publish: unique temp in the same directory, rename over
/// the final path. Any failure removes the temp; the final path is
/// never a partial file.
fn write_atomically(
    dir: &Path,
    final_path: &Path,
    body: &[u8],
) -> Result<(), SubtitleFetchError<std::convert::Infallible>> {
    let stem = final_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("subtitle")
        .to_owned();
    write_atomically_with(dir, final_path, body, &mut || {
        format!("{stem}-{}", random_suffix())
    })
}

/// [`write_atomically`] with the temp-name suffix source injected
/// so collision handling is testable. The temp file is created
/// with `create_new`: a pre-planted symlink (or any file) at a
/// guessed temp name is never followed or truncated — creation
/// fails with `AlreadyExists` and a fresh suffix is tried. The
/// random production suffix makes guessing the name infeasible in
/// the first place; `create_new` + retry is the hard guarantee
/// even if a guess (or a collision) lands.
fn write_atomically_with(
    dir: &Path,
    final_path: &Path,
    body: &[u8],
    next_suffix: &mut dyn FnMut() -> String,
) -> Result<(), SubtitleFetchError<std::convert::Infallible>> {
    use std::io::Write;
    for _ in 0..16 {
        let tmp = dir.join(format!(
            "{TEMP_PREFIX}{}-{}",
            std::process::id(),
            next_suffix()
        ));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        };
        let result = file.write_all(body).and_then(|()| file.flush());
        // Close before rename: Windows cannot rename over/replace
        // a file this process still holds open the same way.
        drop(file);
        let result = result.and_then(|()| std::fs::rename(&tmp, final_path));
        if result.is_err() {
            // Only ever our own just-created temp: create_new
            // proved no planted link is being removed here.
            let _ = std::fs::remove_file(&tmp);
        }
        result?;
        return Ok(());
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not create a unique subtitle temp file",
    )
    .into())
}

/// 128-bit random temp suffix, hex. `RandomState`'s per-thread
/// keys are randomly seeded by std, so hashing pid/counter/time
/// through fresh instances yields a suffix a local planter cannot
/// predict from the (known) URL hash and pid; no new dependency
/// for one suffix. Uniqueness does not rely on this alone —
/// `create_new` + retry in [`write_atomically_with`] handles any
/// collision.
fn random_suffix() -> String {
    use std::hash::BuildHasher;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut suffix = String::with_capacity(32);
    for salt in 0..2u64 {
        // Fresh `RandomState` per half: `hash_one` on a reused
        // instance would make the suffix predictable to anyone who
        // learns one output, defeating the anti-planting purpose.
        let hash = std::collections::hash_map::RandomState::new().hash_one((
            std::process::id(),
            counter,
            nanos,
            salt,
        ));
        suffix.push_str(&format!("{hash:016x}"));
    }
    suffix
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    const SRT: &[u8] = b"1\n00:00:01,000 --> 00:00:02,000\nHello\n";

    #[derive(Default)]
    struct MockTransport {
        queue: Mutex<VecDeque<Result<TransportResponse, TransportError>>>,
        requests: Mutex<Vec<(Url, TrustClass)>>,
        delay: Mutex<Option<Duration>>,
    }

    impl MockTransport {
        fn push(&self, response: Result<TransportResponse, TransportError>) {
            self.queue.lock().unwrap().push_back(response);
        }
        fn request_count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }
        fn classes(&self) -> Vec<TrustClass> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .map(|(_, class)| *class)
                .collect()
        }
    }

    impl SubtitleTransport for MockTransport {
        fn get<'a>(&'a self, request: TransportRequest) -> TransportFuture<'a> {
            Box::pin(async move {
                self.requests
                    .lock()
                    .unwrap()
                    .push((request.url.clone(), request.class));
                let delay = *self.delay.lock().unwrap();
                if let Some(delay) = delay {
                    tokio::time::sleep(delay).await;
                }
                self.queue
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| Err(TransportError::Network("mock queue empty".into())))
            })
        }
    }

    fn ok_response(final_url: &str, body: &[u8]) -> TransportResponse {
        TransportResponse {
            status: 200,
            final_url: Url::parse(final_url).unwrap(),
            content_type: Some("text/plain; charset=utf-8".into()),
            content_length: Some(body.len() as u64),
            chunks: vec![body.to_vec()],
        }
    }

    fn subtitle(url: &str, lang: &str) -> ResolvedSubtitle {
        ResolvedSubtitle {
            addon_id: "org.example.subs".into(),
            addon_name: "Example Subs".into(),
            also_from: Vec::new(),
            id: "sub-1".into(),
            lang: lang.into(),
            label: None,
            encoding: None,
            fps_milli: None,
            release_name: None,
            subtitle_file_name: None,
            url: Url::parse(url).unwrap(),
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cinema-subtitle-fetch-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn dir_entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn fetcher(
        dir: &Path,
        config: SubtitleFetchConfig,
        mock: &Arc<MockTransport>,
    ) -> SubtitleFetcher {
        SubtitleFetcher::from_parts(dir, config, mock.clone() as Arc<dyn SubtitleTransport>)
            .unwrap()
    }

    #[tokio::test]
    async fn fetch_publishes_hashed_file_runs_hook_and_caches() {
        let dir = temp_dir("basic");
        let mock = Arc::new(MockTransport::default());
        let url = "https://subs.example.org/files/movie.srt?token=fixturevalue";
        mock.push(Ok(ok_response(url, SRT)));
        let fetcher = fetcher(&dir, SubtitleFetchConfig::default(), &mock);
        let sub = subtitle(url, "ara");

        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen_hook = seen.clone();
        let fetched = fetcher
            .fetch(&sub, None, move |bytes, lang| {
                seen_hook
                    .lock()
                    .unwrap()
                    .push((bytes.to_vec(), lang.map(str::to_owned)));
                Ok::<_, String>("utf-8")
            })
            .await
            .unwrap();
        assert!(!fetched.from_cache);
        assert_eq!(fetched.format, SubtitleFormat::Srt);
        assert_eq!(fetched.encoding, "utf-8");
        assert_eq!(fetched.bytes_len, SRT.len() as u64);
        assert_eq!(std::fs::read(&fetched.path).unwrap(), SRT);
        // Hashed name: neither filename nor token on disk.
        let name = fetched.path.file_name().unwrap().to_string_lossy();
        assert!(
            !name.contains("movie") && !name.contains("fixturevalue"),
            "{name}"
        );
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[(SRT.to_vec(), Some("ara".into()))]
        );
        assert_eq!(mock.classes(), vec![TrustClass::Public]);

        // Second fetch: cache hit, no request, hook reruns on the
        // cached bytes (encoding choice is per-playback).
        let again = fetcher
            .fetch(&sub, None, |bytes, lang| {
                assert_eq!(bytes, SRT);
                assert_eq!(lang, Some("ara"));
                Ok::<_, String>("cp1256")
            })
            .await
            .unwrap();
        assert!(again.from_cache);
        assert_eq!(again.path, fetched.path);
        assert_eq!(again.encoding, "cp1256");
        assert_eq!(mock.request_count(), 1);
        assert_eq!(fetcher.cached_path(&sub), Some(fetched.path.clone()));

        // remove() deletes exactly our file.
        assert_eq!(fetcher.remove(&sub).unwrap(), 1);
        assert_eq!(fetcher.cached_path(&sub), None);
        assert!(dir_entries(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn egress_refused_before_transport_and_confirmed_local_scoped() {
        let dir = temp_dir("egress");
        let mock = Arc::new(MockTransport::default());
        let fetcher = fetcher(&dir, SubtitleFetchConfig::default(), &mock);

        for bad in [
            "http://subs.example.org/movie.srt",        // plaintext remote
            "https://192.168.1.10/movie.srt",           // LAN literal
            "https://127.0.0.1/movie.srt",              // loopback
            "https://169.254.169.254/movie.srt",        // metadata
            "https://user:pass@subs.example.org/m.srt", // credentials
            "https://subs.example.org:8443/movie.srt",  // non-443
            "https://nas.local/movie.srt",              // mDNS name
        ] {
            let err = fetcher
                .fetch_plain(&subtitle(bad, "eng"), None)
                .await
                .unwrap_err();
            assert!(
                matches!(err, SubtitleFetchError::Egress(_)),
                "{bad} should be egress-refused, got {err:?}"
            );
            assert!(
                !err.to_string().contains("pass"),
                "no credential leak: {err}"
            );
        }
        assert_eq!(mock.request_count(), 0, "transport never dialed");
        assert!(dir_entries(&dir).is_empty());

        // Confirmed-local addon: same-origin subtitle inherits the
        // grant; cross-origin LAN still refuses.
        let base = Url::parse("http://127.0.0.1:7000").unwrap();
        let local_url = "http://127.0.0.1:7000/subs/movie.srt";
        mock.push(Ok(ok_response(local_url, SRT)));
        let fetched = fetcher
            .fetch_plain(&subtitle(local_url, "eng"), Some(&base))
            .await
            .unwrap();
        assert!(fetched.path.exists());
        assert_eq!(mock.classes(), vec![TrustClass::ConfirmedLocal]);

        let err = fetcher
            .fetch_plain(
                &subtitle("http://192.168.1.10/movie.srt", "eng"),
                Some(&base),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, SubtitleFetchError::Egress(_)));
        assert_eq!(mock.request_count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn redirect_to_off_policy_target_refused_no_file() {
        let dir = temp_dir("redirect");
        let mock = Arc::new(MockTransport::default());
        let fetcher = fetcher(&dir, SubtitleFetchConfig::default(), &mock);
        let url = "https://subs.example.org/movie.srt";
        // Transport (or a redirect chain) lands on the LAN: the core
        // re-validation must refuse even though bytes arrived.
        mock.push(Ok(ok_response("https://192.168.1.10/movie.srt", SRT)));
        let err = fetcher
            .fetch_plain(&subtitle(url, "eng"), None)
            .await
            .unwrap_err();
        assert!(matches!(err, SubtitleFetchError::Egress(_)), "{err:?}");
        assert!(dir_entries(&dir).is_empty(), "nothing published");

        // Plaintext downgrade redirect likewise.
        mock.push(Ok(ok_response("http://subs.example.org/movie.srt", SRT)));
        let err = fetcher
            .fetch_plain(&subtitle(url, "eng"), None)
            .await
            .unwrap_err();
        assert!(matches!(err, SubtitleFetchError::Egress(_)));
        assert!(dir_entries(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn size_status_format_and_hook_failures_leave_no_file() {
        let dir = temp_dir("failures");
        let mock = Arc::new(MockTransport::default());
        let config = SubtitleFetchConfig {
            max_bytes: 64,
            max_total_bytes: 4096,
            ..SubtitleFetchConfig::default()
        };
        let fetcher = fetcher(&dir, config, &mock);
        let url = "https://subs.example.org/movie.srt";
        let sub = subtitle(url, "eng");

        // Declared length over cap.
        let mut resp = ok_response(url, SRT);
        resp.content_length = Some(65);
        mock.push(Ok(resp));
        assert!(matches!(
            fetcher.fetch_plain(&sub, None).await,
            Err(SubtitleFetchError::TooLarge { limit: 64 })
        ));

        // Chunked body over cap with no declared length (lying
        // transport: core sums chunks itself).
        let mut resp = ok_response(url, SRT);
        resp.content_length = None;
        resp.chunks = vec![vec![b'x'; 40], vec![b'y'; 40]];
        mock.push(Ok(resp));
        assert!(matches!(
            fetcher.fetch_plain(&sub, None).await,
            Err(SubtitleFetchError::TooLarge { limit: 64 })
        ));

        // HTTP status.
        let mut resp = ok_response(url, SRT);
        resp.status = 404;
        mock.push(Ok(resp));
        assert!(matches!(
            fetcher.fetch_plain(&sub, None).await,
            Err(SubtitleFetchError::HttpStatus(404))
        ));

        // Empty body.
        mock.push(Ok(ok_response(url, b"")));
        assert!(matches!(
            fetcher.fetch_plain(&sub, None).await,
            Err(SubtitleFetchError::Empty)
        ));

        // HTML content type, and HTML body under a text type.
        let mut resp = ok_response(url, b"<html>not found</html>");
        resp.content_type = Some("text/html".into());
        mock.push(Ok(resp));
        assert!(matches!(
            fetcher.fetch_plain(&sub, None).await,
            Err(SubtitleFetchError::UnsupportedContentType(_))
        ));
        mock.push(Ok(ok_response(url, b"<!DOCTYPE html><html>oops</html>")));
        assert!(matches!(
            fetcher.fetch_plain(&sub, None).await,
            Err(SubtitleFetchError::UnsupportedFormat)
        ));

        // Zip bundle under an .srt URL.
        mock.push(Ok(ok_response(url, b"PK\x03\x04rest-of-zip")));
        assert!(matches!(
            fetcher.fetch_plain(&sub, None).await,
            Err(SubtitleFetchError::UnsupportedFormat)
        ));

        // Encoding hook refusal: bytes were fine, nothing published.
        mock.push(Ok(ok_response(url, SRT)));
        let err = fetcher
            .fetch(&sub, None, |_, _| Err::<(), _>("bad encoding".to_owned()))
            .await
            .unwrap_err();
        assert!(matches!(err, SubtitleFetchError::Encoding(_)));

        // Transport failure message is redacted (no signed URL).
        mock.push(Err(TransportError::Network(
            "failed https://subs.example.org/movie.srt?token=fixturevalue".into(),
        )));
        let err = fetcher.fetch_plain(&sub, None).await.unwrap_err();
        assert!(!err.to_string().contains("fixturevalue"), "{err}");

        assert!(
            dir_entries(&dir).is_empty(),
            "no final or temp files: {:?}",
            dir_entries(&dir)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn format_sniffing_beats_url_and_unknown_refused() {
        let dir = temp_dir("format");
        let mock = Arc::new(MockTransport::default());
        let fetcher = fetcher(&dir, SubtitleFetchConfig::default(), &mock);

        // WebVTT body at an .srt URL caches as .vtt.
        let url = "https://subs.example.org/movie.srt";
        mock.push(Ok(ok_response(
            url,
            b"WEBVTT\n\n00:01.000 --> 00:02.000\nHi\n",
        )));
        let fetched = fetcher
            .fetch_plain(&subtitle(url, "eng"), None)
            .await
            .unwrap();
        assert_eq!(fetched.format, SubtitleFormat::Vtt);
        assert_eq!(fetched.path.extension().unwrap(), "vtt");

        // ASS signature, extensionless URL.
        let url = "https://subs.example.org/download?id=7";
        mock.push(Ok(ok_response(
            url,
            b"[Script Info]\nTitle: x\n[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi\n",
        )));
        let fetched = fetcher
            .fetch_plain(&subtitle(url, "eng"), None)
            .await
            .unwrap();
        assert_eq!(fetched.format, SubtitleFormat::Ass);

        // SRT timestamps, extensionless URL, octet-stream.
        let url = "https://subs.example.org/download?id=8";
        let mut resp = ok_response(url, SRT);
        resp.content_type = Some("application/octet-stream".into());
        mock.push(Ok(resp));
        let fetched = fetcher
            .fetch_plain(&subtitle(url, "eng"), None)
            .await
            .unwrap();
        assert_eq!(fetched.format, SubtitleFormat::Srt);

        // Unknown binary, extensionless: refused, no file.
        let url = "https://subs.example.org/download?id=9";
        mock.push(Ok(ok_response(url, &[0x00, 0x01, 0x02, 0x03, 0x04, 0x05])));
        assert!(matches!(
            fetcher.fetch_plain(&subtitle(url, "eng"), None).await,
            Err(SubtitleFetchError::UnsupportedFormat)
        ));
        assert_eq!(fetcher.stats().unwrap().files, 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn timeout_leaves_no_file() {
        let dir = temp_dir("timeout");
        let mock = Arc::new(MockTransport::default());
        *mock.delay.lock().unwrap() = Some(Duration::from_millis(200));
        let config = SubtitleFetchConfig {
            timeout: Duration::from_millis(20),
            ..SubtitleFetchConfig::default()
        };
        let fetcher = fetcher(&dir, config, &mock);
        let url = "https://subs.example.org/movie.srt";
        mock.push(Ok(ok_response(url, SRT)));
        assert!(matches!(
            fetcher.fetch_plain(&subtitle(url, "eng"), None).await,
            Err(SubtitleFetchError::Timeout)
        ));
        assert!(dir_entries(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn prune_evicts_expires_sweeps_temps_keeps_foreign() {
        let dir = temp_dir("prune");
        let mock = Arc::new(MockTransport::default());
        // Room for roughly two SRTs (each ~40 bytes).
        let config = SubtitleFetchConfig {
            max_bytes: 64,
            max_total_bytes: 100,
            ttl: Duration::from_secs(3600),
            ..SubtitleFetchConfig::default()
        };
        let fetcher = fetcher(&dir, config, &mock);
        let now = SystemTime::now();
        let set_mtime = |path: &Path, when: SystemTime| {
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(when)
                .unwrap();
        };

        let mut paths = Vec::new();
        for i in 0..2 {
            let url = format!("https://subs.example.org/m{i}.srt");
            mock.push(Ok(ok_response(&url, SRT)));
            let fetched = fetcher
                .fetch_plain(&subtitle(&url, "eng"), None)
                .await
                .unwrap();
            set_mtime(&fetched.path, now - Duration::from_secs(300 - i * 100));
            paths.push(fetched.path);
        }
        // Third fetch pushes over the total bound: LRU (m0) evicted,
        // the just-fetched file kept.
        let url = "https://subs.example.org/m2.srt";
        mock.push(Ok(ok_response(url, SRT)));
        let third = fetcher
            .fetch_plain(&subtitle(url, "eng"), None)
            .await
            .unwrap();
        assert!(!paths[0].exists(), "LRU evicted");
        assert!(paths[1].exists() && third.path.exists());
        assert!(fetcher.stats().unwrap().total_bytes <= 100);

        // Stale temp swept, fresh temp and foreign file kept.
        let stale_tmp = dir.join(format!("{TEMP_PREFIX}1-dead-0"));
        std::fs::write(&stale_tmp, b"partial").unwrap();
        set_mtime(&stale_tmp, now - Duration::from_secs(7200));
        let fresh_tmp = dir.join(format!("{TEMP_PREFIX}1-live-1"));
        std::fs::write(&fresh_tmp, b"partial").unwrap();
        let foreign = dir.join("keep-me.txt");
        std::fs::write(&foreign, b"user file").unwrap();

        // Age m1 past TTL: prune expires it.
        set_mtime(&paths[1], now - Duration::from_secs(7200));
        let report = fetcher.prune().unwrap();
        assert_eq!(report.removed_expired, 1);
        assert_eq!(report.removed_stale_temps, 1);
        assert!(!paths[1].exists() && !stale_tmp.exists());
        assert!(fresh_tmp.exists() && foreign.exists() && third.path.exists());

        // clear() removes ours (incl. fresh temp), keeps foreign.
        assert_eq!(fetcher.clear().unwrap(), 2);
        assert_eq!(dir_entries(&dir), vec!["keep-me.txt".to_owned()]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn corrupt_cache_entry_refetched() {
        let dir = temp_dir("corrupt");
        let mock = Arc::new(MockTransport::default());
        let config = SubtitleFetchConfig {
            max_bytes: 64,
            max_total_bytes: 4096,
            ..SubtitleFetchConfig::default()
        };
        let fetcher = fetcher(&dir, config, &mock);
        let url = "https://subs.example.org/movie.srt";
        let sub = subtitle(url, "eng");

        // Plant an oversized entry under the right hashed name.
        let stem = cache_stem(&sub);
        std::fs::write(dir.join(format!("{stem}.srt")), vec![b'x'; 100]).unwrap();
        mock.push(Ok(ok_response(url, SRT)));
        let fetched = fetcher.fetch_plain(&sub, None).await.unwrap();
        assert!(!fetched.from_cache);
        assert_eq!(std::fs::read(&fetched.path).unwrap(), SRT);
        assert_eq!(mock.request_count(), 1);

        // Planted garbage within the cap, right name/extension:
        // content re-sniff refuses it as a cache hit and refetches.
        std::fs::write(&fetched.path, b"not a subtitle at all").unwrap();
        mock.push(Ok(ok_response(url, SRT)));
        let fetched = fetcher.fetch_plain(&sub, None).await.unwrap();
        assert!(!fetched.from_cache);
        assert_eq!(std::fs::read(&fetched.path).unwrap(), SRT);
        assert_eq!(mock.request_count(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// C1: a symlink pre-planted at the (previously predictable)
    /// temp name must never be followed: the victim keeps its
    /// bytes and the published file is a regular file, not a link.
    #[cfg(unix)]
    #[test]
    fn temp_symlink_is_not_followed() {
        let dir = temp_dir("temp-symlink");
        let stem = "a".repeat(64);
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"sentinel").unwrap();
        // Plant every name the old pid+stem+counter scheme could
        // pick in this process (counter starts at 0, suite-wide
        // fetches are far below this bound).
        for counter in 0..1024 {
            std::os::unix::fs::symlink(
                &victim,
                dir.join(format!(
                    "{TEMP_PREFIX}{}-{stem}-{counter}",
                    std::process::id()
                )),
            )
            .unwrap();
        }
        let final_path = dir.join(format!("{stem}.srt"));
        write_atomically(&dir, &final_path, SRT).unwrap();
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"sentinel",
            "victim must not be overwritten through a planted temp symlink"
        );
        assert!(
            std::fs::symlink_metadata(&final_path)
                .unwrap()
                .file_type()
                .is_file(),
            "published path must be a regular file, not a symlink"
        );
        assert_eq!(std::fs::read(&final_path).unwrap(), SRT);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// C1 (mechanism): when the first temp name is already taken
    /// by a planted symlink, `create_new` refuses it and the next
    /// suffix is used — the link target is never written.
    #[cfg(unix)]
    #[test]
    fn temp_create_new_retries_past_planted_symlink() {
        let dir = temp_dir("temp-retry");
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"sentinel").unwrap();
        std::os::unix::fs::symlink(
            &victim,
            dir.join(format!("{TEMP_PREFIX}{}-planted", std::process::id())),
        )
        .unwrap();
        let final_path = dir.join(format!("{}.srt", "b".repeat(64)));
        let mut suffixes = ["planted", "safe"].into_iter();
        write_atomically_with(&dir, &final_path, SRT, &mut || {
            suffixes.next().unwrap().to_owned()
        })
        .unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"sentinel");
        assert!(std::fs::symlink_metadata(&final_path)
            .unwrap()
            .file_type()
            .is_file());
        assert_eq!(std::fs::read(&final_path).unwrap(), SRT);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn random_temp_suffixes_are_128_bit_and_distinct() {
        let suffixes: std::collections::HashSet<String> =
            (0..256).map(|_| random_suffix()).collect();
        assert_eq!(suffixes.len(), 256);
        assert!(suffixes
            .iter()
            .all(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())));
    }

    /// C2: neither the URL extension nor the content type vouches
    /// for bytes with no subtitle signature — including after a
    /// cross-host redirect vouched by the initial URL.
    #[tokio::test]
    async fn extension_and_content_type_do_not_vouch_for_unknown_content() {
        let dir = temp_dir("no-vouching");
        let mock = Arc::new(MockTransport::default());
        let fetcher = fetcher(&dir, SubtitleFetchConfig::default(), &mock);

        // Arbitrary binary (MZ head) at an .srt URL, text/plain.
        let url = "https://subs.example.org/movie.srt";
        mock.push(Ok(ok_response(url, b"MZ\x90\x00arbitrary-binary")));
        assert!(matches!(
            fetcher.fetch_plain(&subtitle(url, "eng"), None).await,
            Err(SubtitleFetchError::UnsupportedFormat)
        ));

        // Signature-less text at a .vtt URL with a vouching
        // content type.
        let url = "https://subs.example.org/movie.vtt";
        let mut resp = ok_response(url, b"just some plain text\nno cues here\n");
        resp.content_type = Some("text/vtt".into());
        mock.push(Ok(resp));
        assert!(matches!(
            fetcher.fetch_plain(&subtitle(url, "eng"), None).await,
            Err(SubtitleFetchError::UnsupportedFormat)
        ));

        // Cross-host redirect: initial .srt extension must not
        // vouch for the final host's binary body.
        let url = "https://subs.example.org/redirect.srt";
        mock.push(Ok(ok_response(
            "https://cdn.example.net/payload.srt",
            b"MZ\x90\x00arbitrary-binary",
        )));
        assert!(matches!(
            fetcher.fetch_plain(&subtitle(url, "eng"), None).await,
            Err(SubtitleFetchError::UnsupportedFormat)
        ));
        assert!(dir_entries(&dir).is_empty(), "nothing published");

        // Content signatures still publish without any vouching:
        // SSA ([V4 Styles], not [V4+ Styles]) at an extensionless
        // URL is Ssa, and a single-digit-hour SRT cue is Srt.
        let url = "https://subs.example.org/download?id=ssa";
        mock.push(Ok(ok_response(
            url,
            b"[Script Info]\nTitle: x\n[V4 Styles]\nFormat: Name\n[Events]\nDialogue: Marked=0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi\n",
        )));
        let fetched = fetcher
            .fetch_plain(&subtitle(url, "eng"), None)
            .await
            .unwrap();
        assert_eq!(fetched.format, SubtitleFormat::Ssa);
        assert_eq!(fetched.path.extension().unwrap(), "ssa");

        let url = "https://subs.example.org/download?id=srt";
        mock.push(Ok(ok_response(
            url,
            b"1\n0:00:01,000 --> 0:00:02,500\nHello\n",
        )));
        let fetched = fetcher
            .fetch_plain(&subtitle(url, "eng"), None)
            .await
            .unwrap();
        assert_eq!(fetched.format, SubtitleFormat::Srt);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// C3: an expired-but-valid cache entry is not deleted before
    /// a refetch succeeds; a transient refetch failure serves the
    /// stale copy, and a later successful refetch replaces it.
    /// Publish and cache-hit use the same content criteria, so a
    /// published file always cache-hits while fresh.
    #[tokio::test]
    async fn expired_cache_served_on_refetch_failure_not_deleted() {
        let dir = temp_dir("stale");
        let mock = Arc::new(MockTransport::default());
        let config = SubtitleFetchConfig {
            ttl: Duration::from_secs(3600),
            ..SubtitleFetchConfig::default()
        };
        let fetcher = fetcher(&dir, config, &mock);
        let url = "https://subs.example.org/movie.srt";
        let sub = subtitle(url, "eng");

        mock.push(Ok(ok_response(url, SRT)));
        let fetched = fetcher.fetch_plain(&sub, None).await.unwrap();
        assert!(!fetched.from_cache);
        // Fresh: same criteria publish/cache-hit, no second request.
        let again = fetcher.fetch_plain(&sub, None).await.unwrap();
        assert!(again.from_cache);
        assert_eq!(mock.request_count(), 1);

        // Expire it, then the server fails transiently.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&fetched.path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(7200))
            .unwrap();
        let mut resp = ok_response(url, SRT);
        resp.status = 500;
        resp.chunks = Vec::new();
        mock.push(Ok(resp));
        let stale = fetcher.fetch_plain(&sub, None).await.unwrap();
        assert!(stale.from_cache, "stale copy served on refetch failure");
        assert_eq!(stale.path, fetched.path);
        assert_eq!(std::fs::read(&stale.path).unwrap(), SRT);
        assert_eq!(mock.request_count(), 2);
        // Expired for UI purposes, but looking must not delete it.
        assert_eq!(fetcher.cached_path(&sub), None);
        assert!(fetched.path.exists(), "cached file preserved");

        // A later successful refetch replaces the stale copy.
        let newer: &[u8] = b"1\n00:00:03,000 --> 00:00:04,000\nNewer\n";
        mock.push(Ok(ok_response(url, newer)));
        let refreshed = fetcher.fetch_plain(&sub, None).await.unwrap();
        assert!(!refreshed.from_cache);
        assert_eq!(std::fs::read(&refreshed.path).unwrap(), newer);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// C3 (preservation half): even a corrupt fresh entry is not
    /// deleted until a refetch succeeds and replaces it.
    #[tokio::test]
    async fn corrupt_cache_preserved_until_refetch_succeeds() {
        let dir = temp_dir("corrupt-preserve");
        let mock = Arc::new(MockTransport::default());
        let fetcher = fetcher(&dir, SubtitleFetchConfig::default(), &mock);
        let url = "https://subs.example.org/movie.srt";
        let sub = subtitle(url, "eng");
        let stem = cache_stem(&sub);
        let planted = dir.join(format!("{stem}.srt"));
        std::fs::write(&planted, b"not a subtitle at all").unwrap();

        let mut resp = ok_response(url, SRT);
        resp.status = 500;
        resp.chunks = Vec::new();
        mock.push(Ok(resp));
        assert!(matches!(
            fetcher.fetch_plain(&sub, None).await,
            Err(SubtitleFetchError::HttpStatus(500))
        ));
        assert_eq!(
            std::fs::read(&planted).unwrap(),
            b"not a subtitle at all",
            "entry not deleted before a successful refetch"
        );

        mock.push(Ok(ok_response(url, SRT)));
        let fetched = fetcher.fetch_plain(&sub, None).await.unwrap();
        assert!(!fetched.from_cache);
        assert_eq!(std::fs::read(&fetched.path).unwrap(), SRT);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// cp1256 bytes for `السلام عليكم، مرحبا؟` (legacy Arabic SRT
    /// dialogue, incl. Arabic comma U+060C and question mark
    /// U+061F) — invalid UTF-8, mojibake if handed to mpv as-is.
    const CP1256_ARABIC: &[u8] = &[
        0xC7, 0xE1, 0xD3, 0xE1, 0xC7, 0xE3, b' ', 0xDA, 0xE1, 0xED, 0xDF, 0xE3, 0xA1, b' ', 0xE3,
        0xD1, 0xCD, 0xC8, 0xC7, 0xBF,
    ];

    fn cp1256_srt() -> Vec<u8> {
        let mut body = Vec::new();
        for cue in 1..=3 {
            body.extend_from_slice(
                format!("{cue}\n00:00:{cue:02},000 --> 00:00:{cue:02},900\n").as_bytes(),
            );
            body.extend_from_slice(CP1256_ARABIC);
            body.extend_from_slice(b"\n\n");
        }
        body
    }

    fn utf8_arabic_srt() -> Vec<u8> {
        let mut body = String::new();
        for cue in 1..=3 {
            body.push_str(&format!(
                "{cue}\n00:00:{cue:02},000 --> 00:00:{cue:02},900\nالسلام عليكم، مرحبا؟\n\n"
            ));
        }
        body.into_bytes()
    }

    #[tokio::test]
    async fn fetch_plain_transcodes_cp1256_arabic_to_utf8() {
        let dir = temp_dir("cp1256");
        let mock = Arc::new(MockTransport::default());
        let url = "https://subs.example.org/arabic.srt";
        mock.push(Ok(ok_response(url, &cp1256_srt())));
        let fetcher = fetcher(&dir, SubtitleFetchConfig::default(), &mock);
        let sub = subtitle(url, "ara");

        let fetched = fetcher.fetch_plain(&sub, None).await.unwrap();
        let on_disk = std::fs::read(&fetched.path).unwrap();
        assert_eq!(on_disk, utf8_arabic_srt());
        assert!(std::str::from_utf8(&on_disk).is_ok());
        assert_eq!(fetched.bytes_len, on_disk.len() as u64);

        // Cache hit serves the transcoded file, no second request.
        let again = fetcher.fetch_plain(&sub, None).await.unwrap();
        assert!(again.from_cache);
        assert_eq!(std::fs::read(&again.path).unwrap(), utf8_arabic_srt());
        assert_eq!(mock.request_count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn fetch_plain_language_hint_rescues_sparse_cp1256() {
        // Mostly-English line with one Arabic word: the byte
        // heuristic alone reads cp1252; declared `ara` is decisive.
        let dir = temp_dir("cp1256-sparse");
        let mock = Arc::new(MockTransport::default());
        let url = "https://subs.example.org/sparse.srt";
        let mut body = b"1\n00:00:01,000 --> 00:00:02,000\nHello ".to_vec();
        body.extend_from_slice(&CP1256_ARABIC[..6]); // السلام
        body.extend_from_slice(b" world, this is a longer English line\n");
        mock.push(Ok(ok_response(url, &body)));
        let fetcher = fetcher(&dir, SubtitleFetchConfig::default(), &mock);

        let fetched = fetcher
            .fetch_plain(&subtitle(url, "ara"), None)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(&fetched.path).unwrap(),
            "1\n00:00:01,000 --> 00:00:02,000\nHello السلام world, this is a longer English line\n"
                .as_bytes()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn fetch_plain_declared_encoding_is_authoritative() {
        // The declared `SubEncoding` must reach the transcoder:
        // sparse Arabic under `und` (no language hint, byte
        // heuristic reads cp1252) transcodes as Arabic when the
        // addon declared CP1256 — previously the declaration was
        // dropped here and the mojibake was published as valid
        // UTF-8, which no downstream codepage could undo.
        let dir = temp_dir("declared-encoding");
        let mock = Arc::new(MockTransport::default());
        let fetcher = fetcher(&dir, SubtitleFetchConfig::default(), &mock);
        let url = "https://subs.example.org/declared.srt";
        let mut sparse = b"1\n00:00:01,000 --> 00:00:02,000\nHello ".to_vec();
        sparse.extend_from_slice(&CP1256_ARABIC[..6]); // السلام
        sparse.extend_from_slice(b" world, this is a longer English line\n");

        // Same URL, hintless row first: heuristic cp1252 file.
        mock.push(Ok(ok_response(url, &sparse)));
        let hintless = fetcher
            .fetch_plain(&subtitle(url, "und"), None)
            .await
            .unwrap();
        assert_ne!(
            std::fs::read(&hintless.path).unwrap(),
            "1\n00:00:01,000 --> 00:00:02,000\nHello السلام world, this is a longer English line\n"
                .as_bytes()
        );

        // Declared row for the same URL: separate cache entry,
        // refetched and transcoded with the declared table —
        // the hintless transcode must not poison it.
        mock.push(Ok(ok_response(url, &sparse)));
        let mut declared = subtitle(url, "und");
        declared.encoding = Some("CP1256".into());
        let fetched = fetcher.fetch_plain(&declared, None).await.unwrap();
        assert!(!fetched.from_cache);
        assert_ne!(fetched.path, hintless.path);
        assert_eq!(mock.request_count(), 2);
        assert_eq!(
            std::fs::read(&fetched.path).unwrap(),
            "1\n00:00:01,000 --> 00:00:02,000\nHello السلام world, this is a longer English line\n"
                .as_bytes()
        );
        // And its cache hit stays Arabic with no third request.
        let again = fetcher.fetch_plain(&declared, None).await.unwrap();
        assert!(again.from_cache);
        assert_eq!(again.path, fetched.path);
        assert_eq!(mock.request_count(), 2);

        // Declared other codepage (dense bytes the heuristic
        // would call cp1256): byte-identical, for the player's
        // declared-encoding forwarding — never forced through
        // a wrong table here.
        let url2 = "https://subs.example.org/declared-other.srt";
        mock.push(Ok(ok_response(url2, &cp1256_srt())));
        let mut other = subtitle(url2, "und");
        other.encoding = Some("CP1251".into());
        let fetched = fetcher.fetch_plain(&other, None).await.unwrap();
        assert_eq!(std::fs::read(&fetched.path).unwrap(), cp1256_srt());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn fetch_plain_transcodes_cp1252_and_preserves_unicode() {
        let dir = temp_dir("cp1252-unicode");
        let mock = Arc::new(MockTransport::default());
        let fetcher = fetcher(&dir, SubtitleFetchConfig::default(), &mock);

        // Legacy Western (cp1252) French -> UTF-8.
        let url = "https://subs.example.org/french.srt";
        mock.push(Ok(ok_response(
            url,
            b"1\n00:00:01,000 --> 00:00:02,000\nCaf\xE9, o\xF9 est la gare? Tr\xE8s bien.\n",
        )));
        let fetched = fetcher
            .fetch_plain(&subtitle(url, "fra"), None)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(&fetched.path).unwrap(),
            "1\n00:00:01,000 --> 00:00:02,000\nCafé, où est la gare? Très bien.\n".as_bytes()
        );

        // Valid UTF-8 (with and without BOM) and UTF-16LE/BE with
        // BOM are published byte-identical: never "repaired".
        let utf8 = utf8_arabic_srt();
        let mut utf8_bom = vec![0xEF, 0xBB, 0xBF];
        utf8_bom.extend_from_slice(&utf8);
        let text = String::from_utf8(utf8.clone()).unwrap();
        let mut utf16le = vec![0xFF, 0xFE];
        utf16le.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        let mut utf16be = vec![0xFE, 0xFF];
        utf16be.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
        for (i, body) in [utf8, utf8_bom, utf16le, utf16be].into_iter().enumerate() {
            let url = format!("https://subs.example.org/unicode{i}.srt");
            mock.push(Ok(ok_response(&url, &body)));
            let fetched = fetcher
                .fetch_plain(&subtitle(&url, "ara"), None)
                .await
                .unwrap();
            assert_eq!(std::fs::read(&fetched.path).unwrap(), body, "case {i}");
            assert_eq!(fetched.bytes_len, body.len() as u64);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn fetch_plain_repairs_legacy_cache_and_stale_entries() {
        let dir = temp_dir("cp1256-cache");
        let mock = Arc::new(MockTransport::default());
        let fetcher = fetcher(&dir, SubtitleFetchConfig::default(), &mock);
        let url = "https://subs.example.org/cached-arabic.srt";
        let sub = subtitle(url, "ara");
        // A pre-fix cache entry: raw cp1256 under our hashed name.
        let planted = dir.join(format!("{}.srt", cache_stem(&sub)));
        std::fs::write(&planted, cp1256_srt()).unwrap();

        // Fresh hit: transcoded in place, no request.
        let fetched = fetcher.fetch_plain(&sub, None).await.unwrap();
        assert!(fetched.from_cache);
        assert_eq!(std::fs::read(&fetched.path).unwrap(), utf8_arabic_srt());
        assert_eq!(mock.request_count(), 0);

        // Expired legacy entry + failing refetch: stale copy is
        // still transcoded for the player, but stays expired so
        // the next fetch retries the refetch.
        std::fs::write(&planted, cp1256_srt()).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&planted)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(48 * 3600))
            .unwrap();
        let mut resp = ok_response(url, SRT);
        resp.status = 500;
        resp.chunks = Vec::new();
        mock.push(Ok(resp));
        let stale = fetcher.fetch_plain(&sub, None).await.unwrap();
        assert!(stale.from_cache);
        assert_eq!(std::fs::read(&stale.path).unwrap(), utf8_arabic_srt());
        assert_eq!(fetcher.cached_path(&sub), None, "still expired");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn fetch_plain_transcode_over_cap_refused_no_file() {
        // Input fits the cap exactly; its UTF-8 expansion does
        // not. Refuse rather than publish an over-cap file.
        let body = cp1256_srt();
        let dir = temp_dir("cp1256-cap");
        let mock = Arc::new(MockTransport::default());
        let config = SubtitleFetchConfig {
            max_bytes: body.len() as u64,
            max_total_bytes: 64 * 1024,
            ..SubtitleFetchConfig::default()
        };
        let fetcher = fetcher(&dir, config, &mock);
        let url = "https://subs.example.org/big-arabic.srt";
        mock.push(Ok(ok_response(url, &body)));
        assert!(matches!(
            fetcher.fetch_plain(&subtitle(url, "ara"), None).await,
            Err(SubtitleFetchError::TooLarge { limit }) if limit == body.len() as u64
        ));
        assert!(dir_entries(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn hook_fetch_keeps_original_bytes_for_caller_codepage() {
        // Generic `fetch` is the caller-owns-encoding path: the
        // hook sees (and the file keeps) the original cp1256
        // bytes, so a caller setting `sub-codepage=cp1256` is
        // not double-converted. Only `fetch_plain` transcodes.
        let dir = temp_dir("hook-original");
        let mock = Arc::new(MockTransport::default());
        let url = "https://subs.example.org/hook-arabic.srt";
        mock.push(Ok(ok_response(url, &cp1256_srt())));
        let fetcher = fetcher(&dir, SubtitleFetchConfig::default(), &mock);
        let fetched = fetcher
            .fetch(&subtitle(url, "ara"), None, |bytes, lang| {
                assert_eq!(bytes, cp1256_srt().as_slice());
                assert_eq!(lang, Some("ara"));
                Ok::<_, String>("cp1256")
            })
            .await
            .unwrap();
        assert_eq!(fetched.encoding, "cp1256");
        assert_eq!(std::fs::read(&fetched.path).unwrap(), cp1256_srt());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn transcode_leaves_undecidable_and_other_codepages_alone() {
        let cap = MAX_SUBTITLE_FETCH_BYTES;
        // Declared Russian legacy bytes are cp1251, not cp1256:
        // byte-identical rather than corrupted through a table.
        let mut russian = b"1\n00:00:01,000 --> 00:00:02,000\n".to_vec();
        russian.extend_from_slice(&[0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2]);
        assert_eq!(
            transcode_legacy_to_utf8(&russian, Some("rus"), None, cap)
                .unwrap()
                .as_ref(),
            russian.as_slice()
        );
        // Undeclared dense high bytes outside the Arabic letter
        // range: undecidable, left for mpv `auto`.
        let mut dense = b"1\n00:00:01,000 --> 00:00:02,000\n".to_vec();
        dense.extend_from_slice(&[0xF0; 64]);
        assert_eq!(
            transcode_legacy_to_utf8(&dense, None, None, cap)
                .unwrap()
                .as_ref(),
            dense.as_slice()
        );
        // BOM-less UTF-16LE Arabic (invalid UTF-8, NUL parity):
        // never misread as cp1256.
        let text = "1\n00:00:01,000 --> 00:00:02,000\nالسلام عليكم مرحبا بالعالم\n";
        let utf16le: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(
            transcode_legacy_to_utf8(&utf16le, Some("ara"), None, cap)
                .unwrap()
                .as_ref(),
            utf16le.as_slice()
        );
        // Undeclared dense cp1256 still transcodes by heuristic.
        assert_eq!(
            transcode_legacy_to_utf8(&cp1256_srt(), None, None, cap)
                .unwrap()
                .as_ref(),
            utf8_arabic_srt().as_slice()
        );
        // Declared encoding outranks language and heuristic, in
        // any spelling; `Unknown|0` and a mislabelled `UTF-8`
        // fall back to them; any other declaration is left
        // byte-identical for player-side forwarding.
        assert_eq!(
            transcode_legacy_to_utf8(&cp1256_srt(), Some("fra"), Some("windows-1256"), cap)
                .unwrap()
                .as_ref(),
            utf8_arabic_srt().as_slice()
        );
        for declared in ["CP1251", "GB18030", "MacRoman", "banana"] {
            assert_eq!(
                transcode_legacy_to_utf8(&cp1256_srt(), Some("ara"), Some(declared), cap)
                    .unwrap()
                    .as_ref(),
                cp1256_srt().as_slice(),
                "declared {declared} left alone"
            );
        }
        for declared in ["Unknown|0", "UTF-8", "ASCII", "auto"] {
            assert_eq!(
                transcode_legacy_to_utf8(&cp1256_srt(), None, Some(declared), cap)
                    .unwrap()
                    .as_ref(),
                utf8_arabic_srt().as_slice(),
                "declared {declared} falls back to heuristic"
            );
        }
        // Declared CP1256 over already-UTF-8 bytes stands down:
        // Unicode bytes are never double-decoded.
        assert_eq!(
            transcode_legacy_to_utf8(&utf8_arabic_srt(), Some("ara"), Some("CP1256"), cap)
                .unwrap()
                .as_ref(),
            utf8_arabic_srt().as_slice()
        );
    }

    #[test]
    fn config_bounds_validated() {
        let dir = temp_dir("config");
        for bad in [
            SubtitleFetchConfig {
                max_bytes: 0,
                ..Default::default()
            },
            SubtitleFetchConfig {
                max_bytes: MAX_SUBTITLE_FETCH_BYTES + 1,
                max_total_bytes: MAX_SUBTITLE_FETCH_BYTES * 2,
                ..Default::default()
            },
            SubtitleFetchConfig {
                max_bytes: 100,
                max_total_bytes: 99,
                ..Default::default()
            },
            SubtitleFetchConfig {
                timeout: Duration::ZERO,
                ..Default::default()
            },
            SubtitleFetchConfig {
                timeout: MAX_SUBTITLE_FETCH_TIMEOUT + Duration::from_secs(1),
                ..Default::default()
            },
        ] {
            assert!(
                matches!(
                    SubtitleFetcher::with_config(&dir, bad),
                    Err(SubtitleFetchError::InvalidConfig(_))
                ),
                "{bad:?} should be invalid"
            );
        }
        assert!(SubtitleFetcher::new(&dir).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
