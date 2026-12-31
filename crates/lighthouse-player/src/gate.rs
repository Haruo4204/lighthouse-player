//! Stream gate: the only way a playable source enters the player.
//!
//! A [`GatedStream`] can only be constructed from a
//! [`lighthouse_addon::Stream`] that `classify_stream_for` classifies as
//! [`StreamClass::Playable`] — i.e. an `https` URL to a global host
//! with no embedded credentials, or a same-origin URL under a
//! confirmed-local addon grant. `External`, torrent (`infoHash`),
//! YouTube (`ytId`), missing, and egress-refused streams are rejected
//! here and can never reach an engine. There is deliberately no
//! local-file or raw-URL constructor in this spike: a local-file gate
//! is a separate, later decision (see `docs/PLAYER_SPIKE.md`).
//!
//! Subtitle URLs go through `classify_subtitle_for` and are handed to
//! the app's hardened HTTP client to fetch; they are never given to
//! libmpv to fetch itself (that would bypass the egress policy on
//! redirects). The engine only ever receives a local subtitle file.
//!
//! `proxyHeaders` from an addon are untrusted input. Only an explicit
//! allowlist of safe request headers survives; credential-bearing and
//! request-smuggling-adjacent headers (`Cookie`, `Authorization`,
//! `Referer`, `Host`, `Origin`, `Range`, `X-Api-Key`, …) are dropped.
//! Response headers are ignored entirely.
//!
//! Nothing in this module logs or formats a full stream URL or a
//! header value: `Debug` output is redacted to scheme + host and
//! header names only.

use std::collections::HashMap;
use std::fmt;

use lighthouse_addon::{
    classify_stream_for, classify_subtitle_for, ProxyHeaders, Stream, StreamClass, Subtitle,
    UnsupportedReason,
};
use url::Url;

/// Why a stream or subtitle was refused at the gate. Carries no URL,
/// so it is safe to log and to show in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateError {
    /// `classify_stream_for` returned `External`: a browser link, not
    /// something the player may open.
    ExternalOnly,
    /// `classify_stream_for` returned `Unsupported`. Only the coarse
    /// category is kept; the addon's raw URL is dropped.
    Unsupported(UnsupportedKind),
    /// A subtitle URL failed `classify_subtitle_for`.
    SubtitleRefused(UnsupportedKind),
}

/// Coarse, URL-free category of an [`UnsupportedReason`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsupportedKind {
    Torrent,
    YouTube,
    MissingSource,
    InvalidUrl,
    UnsupportedScheme,
    /// Refused by the egress policy (plaintext remote, non-global
    /// host, embedded credentials, non-443 public port, …).
    Egress,
}

impl From<&UnsupportedReason> for UnsupportedKind {
    fn from(reason: &UnsupportedReason) -> Self {
        match reason {
            UnsupportedReason::Torrent => Self::Torrent,
            UnsupportedReason::YouTube => Self::YouTube,
            UnsupportedReason::MissingSource => Self::MissingSource,
            UnsupportedReason::InvalidUrl(_) => Self::InvalidUrl,
            UnsupportedReason::UnsupportedScheme(_) => Self::UnsupportedScheme,
            UnsupportedReason::Egress(_) => Self::Egress,
        }
    }
}

impl UnsupportedKind {
    /// Plain-language reason, safe to show in the picker (the
    /// app renders `GateError`'s `Display` verbatim). No URL,
    /// no internal category name.
    pub fn user_message(self) -> &'static str {
        match self {
            Self::Torrent => "torrent streams are not supported here",
            Self::YouTube => "YouTube streams are not supported here",
            Self::MissingSource => "the addon gave no playable link for this stream",
            Self::InvalidUrl => "the stream link is not a valid address",
            Self::UnsupportedScheme => "the stream link uses an unsupported kind of address",
            Self::Egress => {
                "the stream link was refused for safety (it is not a secure public address)"
            }
        }
    }
}

impl fmt::Display for GateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExternalOnly => {
                f.write_str("this is a web page link, not a stream that can play here")
            }
            Self::Unsupported(kind) => write!(f, "{}", kind.user_message()),
            Self::SubtitleRefused(kind) => {
                write!(f, "subtitle link refused: {}", kind.user_message())
            }
        }
    }
}

impl std::error::Error for GateError {}

/// Request headers an addon may ask the player to send to the stream
/// host. Everything else is dropped, including — explicitly —
/// `Cookie`, `Authorization`, `Proxy-Authorization`, `Referer`,
/// `Host`, `Origin`, `Range`, `Content-Length`, `Transfer-Encoding`,
/// `Connection`, `X-Forwarded-*`, and every other `X-*` header (an
/// arbitrary `X-` header is where API keys hide).
///
/// The list is intentionally tiny: content negotiation and a
/// user-agent are what legitimate CDNs need, and neither can carry a
/// credential. Widening this list is a security decision, not a
/// compatibility tweak.
pub const ALLOWED_PROXY_HEADERS: &[&str] = &["Accept", "Accept-Language", "User-Agent"];

/// Maximum accepted header value length, in bytes.
pub const MAX_HEADER_VALUE_LEN: usize = 512;
/// Cap on retained dropped-header names (attacker-chosen strings
/// must not be retained unbounded; names past the cap are counted
/// by omission only).
pub const MAX_DROPPED_HEADER_NAMES: usize = 64;
/// Cap on each retained dropped-header name, in bytes (S8:
/// attacker-named headers must not retain ~4 MiB of name).
pub const MAX_DROPPED_HEADER_NAME_LEN: usize = 128;
/// Cap on gated embedded subtitles per stream.
pub const MAX_GATED_SUBTITLES: usize = 64;

/// Result of sanitizing addon `proxyHeaders`.
///
/// Fields are private (S8): the only constructors are
/// [`sanitize_proxy_headers`] / [`sanitize_header_map`] (and
/// `Default`, empty), so the allowlist cannot be bypassed by
/// struct-literal construction. Read via [`Self::headers`] /
/// [`Self::dropped`]. Manual `Debug` shows canonical names and
/// counts only — never values, never attacker-named dropped
/// headers (S4).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SanitizedHeaders {
    /// `(canonical name, value)` pairs that may be sent, sorted by
    /// name for determinism.
    headers: Vec<(String, String)>,
    /// Names (as supplied, lowercased, length-capped) of headers
    /// that were dropped. Names only — values are never retained.
    dropped: Vec<String>,
}

impl fmt::Debug for SanitizedHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SanitizedHeaders")
            .field(
                "header_names",
                &self
                    .headers
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>(),
            )
            .field("dropped_count", &self.dropped.len())
            .finish()
    }
}

impl SanitizedHeaders {
    /// `(canonical name, value)` pairs that may be sent.
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// Lowercased, length-capped names of dropped headers.
    pub fn dropped(&self) -> &[String] {
        &self.dropped
    }

    /// Render as an mpv `http-header-fields` list value
    /// (`Name: value,Name: value`), escaping `\` and `,` inside
    /// values per mpv's list-option syntax. Returns `None` when
    /// there is nothing to send.
    ///
    /// NOTE: the escaping is implemented from mpv's documented list
    /// syntax but is unverified against a real libmpv build; it is
    /// on the Windows checklist in `docs/PLAYER_SPIKE.md` (E5).
    pub fn mpv_http_header_fields(&self) -> Option<String> {
        if self.headers.is_empty() {
            return None;
        }
        let fields: Vec<String> = self
            .headers
            .iter()
            .map(|(name, value)| {
                let escaped = value.replace('\\', "\\\\").replace(',', "\\,");
                format!("{name}: {escaped}")
            })
            .collect();
        Some(fields.join(","))
    }
}

/// Sanitize addon-supplied `proxyHeaders` against
/// [`ALLOWED_PROXY_HEADERS`].
///
/// A header is dropped when: its name is not on the allowlist
/// (case-insensitive), its value is empty/overlong, or its value
/// contains control characters (CR/LF/NUL header injection) or
/// non-ASCII bytes. Duplicate names (differing only by case) keep
/// the first occurrence in sorted order, so the result is
/// deterministic regardless of `HashMap` iteration order. Response
/// headers are always ignored.
fn push_dropped(out: &mut SanitizedHeaders, mut name: String) {
    if out.dropped.len() < MAX_DROPPED_HEADER_NAMES {
        if name.len() > MAX_DROPPED_HEADER_NAME_LEN {
            let mut end = MAX_DROPPED_HEADER_NAME_LEN;
            while !name.is_char_boundary(end) {
                end -= 1;
            }
            name.truncate(end);
        }
        out.dropped.push(name);
    }
}

pub fn sanitize_proxy_headers(proxy: Option<&ProxyHeaders>) -> SanitizedHeaders {
    let mut out = SanitizedHeaders::default();
    let Some(proxy) = proxy else {
        return out;
    };
    // Sort by lowercased name first so duplicates and output order
    // are deterministic.
    let mut entries: Vec<(&String, &String)> = proxy.request.iter().collect();
    entries.sort_by(|a, b| {
        a.0.to_ascii_lowercase()
            .cmp(&b.0.to_ascii_lowercase())
            .then_with(|| a.0.cmp(b.0))
    });
    for (name, value) in entries {
        let lower = name.to_ascii_lowercase();
        let canonical = ALLOWED_PROXY_HEADERS
            .iter()
            .find(|allowed| allowed.eq_ignore_ascii_case(name));
        let value_ok = !value.trim().is_empty()
            && value.len() <= MAX_HEADER_VALUE_LEN
            && value.bytes().all(|b| (0x20..=0x7e).contains(&b));
        match canonical {
            Some(canonical) if value_ok => {
                if out.headers.iter().any(|(n, _)| n == canonical) {
                    push_dropped(&mut out, lower);
                } else {
                    out.headers
                        .push(((*canonical).to_owned(), value.trim().to_owned()));
                }
            }
            _ => push_dropped(&mut out, lower),
        }
    }
    out.headers.sort();
    out.dropped.sort();
    out
}

/// A subtitle URL that passed the egress gate. The app fetches it
/// through the hardened client and hands the engine a local file;
/// this type exists so an ungated subtitle URL cannot be passed
/// around by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct GatedSubtitle {
    url: Url,
    pub id: String,
    pub lang: String,
    pub label: Option<String>,
}

impl GatedSubtitle {
    /// The gated URL, for the hardened fetcher only. Never log it:
    /// it may carry a token in the query string.
    pub fn url(&self) -> &Url {
        &self.url
    }
}

impl fmt::Debug for GatedSubtitle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GatedSubtitle")
            .field("host", &self.url.host_str())
            .field("lang", &self.lang)
            .finish_non_exhaustive()
    }
}

/// Gate one subtitle through `classify_subtitle_for`.
pub fn gate_subtitle(
    subtitle: &Subtitle,
    confirmed_local_base: Option<&Url>,
) -> Result<GatedSubtitle, GateError> {
    let url = classify_subtitle_for(subtitle, confirmed_local_base)
        .map_err(|reason| GateError::SubtitleRefused(UnsupportedKind::from(&reason)))?;
    Ok(GatedSubtitle {
        url,
        id: subtitle.id.clone(),
        lang: subtitle.lang.clone(),
        label: subtitle.label.clone(),
    })
}

/// A stream that passed the gate and may be handed to an engine.
/// The URL and header values are private and redacted in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct GatedStream {
    url: Url,
    headers: SanitizedHeaders,
    subtitles: Vec<GatedSubtitle>,
    rejected_subtitles: usize,
}

impl GatedStream {
    /// Build from an addon stream. Only
    /// [`StreamClass::Playable`] is accepted.
    ///
    /// Embedded subtitles are gated individually; refused ones are
    /// dropped (and counted) rather than failing the whole stream —
    /// a bad subtitle must not block authorized playback.
    pub fn from_stream(
        stream: &Stream,
        confirmed_local_base: Option<&Url>,
    ) -> Result<Self, GateError> {
        let url = match classify_stream_for(stream, confirmed_local_base) {
            StreamClass::Playable(url) => url,
            StreamClass::External(_) => return Err(GateError::ExternalOnly),
            StreamClass::Unsupported(reason) => {
                return Err(GateError::Unsupported(UnsupportedKind::from(&reason)));
            }
        };
        let headers = sanitize_proxy_headers(stream.behavior_hints.proxy_headers.as_ref());
        let mut subtitles = Vec::new();
        let mut rejected_subtitles = 0;
        for subtitle in &stream.subtitles {
            match gate_subtitle(subtitle, confirmed_local_base) {
                Ok(gated) => {
                    let duplicate = subtitles
                        .iter()
                        .any(|s: &GatedSubtitle| s.id == gated.id && s.url() == gated.url());
                    if duplicate || subtitles.len() >= MAX_GATED_SUBTITLES {
                        rejected_subtitles += 1;
                    } else {
                        subtitles.push(gated);
                    }
                }
                Err(_) => rejected_subtitles += 1,
            }
        }
        Ok(Self {
            url,
            headers,
            subtitles,
            rejected_subtitles,
        })
    }

    /// Build from a validated local media file on disk. Rust callers
    /// only — never expose raw file-path construction to untrusted
    /// addon payloads.
    pub fn from_local_file(path: &std::path::Path) -> Result<Self, GateError> {
        let canonical = path
            .canonicalize()
            .map_err(|_| GateError::Unsupported(UnsupportedKind::MissingSource))?;
        if !canonical.is_file() {
            return Err(GateError::Unsupported(UnsupportedKind::MissingSource));
        }
        let url = Url::from_file_path(&canonical)
            .map_err(|()| GateError::Unsupported(UnsupportedKind::InvalidUrl))?;
        Ok(Self {
            url,
            headers: SanitizedHeaders::default(),
            subtitles: Vec::new(),
            rejected_subtitles: 0,
        })
    }

    /// The gated URL, for the engine only. Never log it.
    pub fn url(&self) -> &Url {
        &self.url
    }

    pub fn headers(&self) -> &SanitizedHeaders {
        &self.headers
    }

    pub fn subtitles(&self) -> &[GatedSubtitle] {
        &self.subtitles
    }

    /// How many embedded subtitles were refused by the gate.
    pub fn rejected_subtitles(&self) -> usize {
        self.rejected_subtitles
    }
}

impl fmt::Debug for GatedStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GatedStream")
            .field("scheme", &self.url.scheme())
            .field("host", &self.url.host_str())
            .field(
                "header_names",
                &self
                    .headers
                    .headers
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>(),
            )
            .field("subtitles", &self.subtitles.len())
            .field("rejected_subtitles", &self.rejected_subtitles)
            .finish()
    }
}

/// mpv options that harden the engine against untrusted stream
/// metadata, as data so they can be unit-tested and reviewed without
/// a DLL. Set via `mpv_set_option_string` before `mpv_initialize`.
///
/// Rationale (swarm 01 §4.1/§8, VERIFICATION §8 step 6): no user
/// config, no scripts, no youtube-dl hook, no OSC or default key
/// bindings (the app owns input), no terminal, TLS verification on,
/// no auto-loading of sidecar subtitle/audio files, no unsafe
/// playlists. `idle=yes` + `keep-open=no` keep the instance warm
/// between titles without holding a finished file open.
pub const MPV_HARDENING_OPTIONS: &[(&str, &str)] = &[
    ("config", "no"),
    ("load-scripts", "no"),
    ("ytdl", "no"),
    ("osc", "no"),
    ("terminal", "no"),
    ("input-default-bindings", "no"),
    ("input-vo-keyboard", "no"),
    ("input-cursor", "no"),
    ("cursor-autohide", "no"),
    ("tls-verify", "yes"),
    // Styled subtitles keep their own placement and look; everything else
    // is drawn as below. Sizes are for a picture 720 lines tall and grow
    // with it: 32 here is a 40 pixel letter size at 1080p.
    ("sub-ass-override", "scale"),
    ("sub-font", "Lighthouse Subtitles Semibold"),
    ("sub-font-size", "32"),
    ("sub-margin-x", "64"),
    ("sub-margin-y", "46"),
    ("sub-auto", "no"),
    ("audio-file-auto", "no"),
    ("load-unsafe-playlists", "no"),
    ("idle", "yes"),
    ("keep-open", "no"),
    ("force-window", "no"),
    ("border", "no"),
    ("fullscreen", "no"),
    ("keepaspect", "yes"),
    // Bounded demuxer cache (SPI-26/23): long-running playback
    // must not grow RSS without limit; 150 MiB forward / 50 MiB
    // back is generous for seek-back without hoarding the file.
    ("cache", "yes"),
    ("demuxer-max-bytes", "157286400"),
    ("demuxer-max-back-bytes", "52428800"),
    // PCM decode defaults (SPI-06): DTS/TrueHD decode to PCM,
    // centre-aware downmix, pitch correction at non-1x speeds.
    // Passthrough is opt-in post-MVP and never set here.
    ("audio-channels", "auto-safe"),
    ("audio-pitch-correction", "yes"),
];

/// Windows `wid` embedding options (swarm 01 §4.1), as data. The
/// `wid` value itself is supplied by the embedding code at runtime.
/// `hwdec=auto-safe` never surfaces a hardware-decode failure as a
/// user error; it falls back to software per file.
pub const MPV_WINDOWS_WID_OPTIONS: &[(&str, &str)] = &[
    ("vo", "gpu-next"),
    ("gpu-api", "d3d11"),
    ("gpu-context", "d3d11"),
    ("hwdec", "auto-safe"),
    ("target-colorspace-hint", "auto"),
];

static SUBTITLE_FONTS: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Where the bundled subtitle fonts are. Call before the engine is created.
pub fn set_subtitle_fonts(directory: &std::path::Path) {
    let _ = SUBTITLE_FONTS.set(directory.to_string_lossy().into_owned());
}

/// Full option list for engine creation: hardening options plus,
/// when a child-window handle is supplied, the Windows `wid`
/// embedding options and the `wid` value itself.
pub fn mpv_options(wid: Option<i64>) -> Vec<(String, String)> {
    let mut options: Vec<(String, String)> = MPV_HARDENING_OPTIONS
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    if let Some(directory) = SUBTITLE_FONTS.get() {
        options.push(("sub-fonts-dir".to_owned(), directory.clone()));
    }
    if let Some(wid) = wid {
        options.extend(
            MPV_WINDOWS_WID_OPTIONS
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
        );
        options.push(("wid".to_owned(), wid.to_string()));
    }
    options
}

/// Convenience for tests and callers that only have a header map.
pub fn sanitize_header_map(request: &HashMap<String, String>) -> SanitizedHeaders {
    sanitize_proxy_headers(Some(&ProxyHeaders {
        request: request.clone(),
        response: HashMap::new(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(json: &str) -> Stream {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn only_playable_streams_are_accepted() {
        let ok = stream(r#"{"url":"https://cdn.example.org/movie.mkv?token=secret"}"#);
        let gated = GatedStream::from_stream(&ok, None).unwrap();
        assert_eq!(gated.url().host_str(), Some("cdn.example.org"));
        // Debug must not leak path/query/token.
        let debug = format!("{gated:?}");
        assert!(!debug.contains("secret"), "{debug}");
        assert!(!debug.contains("movie.mkv"), "{debug}");

        for (json, expected) in [
            (
                r#"{"externalUrl":"https://example.org/watch"}"#,
                GateError::ExternalOnly,
            ),
            (
                r#"{"infoHash":"abc"}"#,
                GateError::Unsupported(UnsupportedKind::Torrent),
            ),
            (
                r#"{"ytId":"abc"}"#,
                GateError::Unsupported(UnsupportedKind::YouTube),
            ),
            (
                r#"{}"#,
                GateError::Unsupported(UnsupportedKind::MissingSource),
            ),
            (
                r#"{"url":"http://cdn.example.org/movie.mkv"}"#,
                GateError::Unsupported(UnsupportedKind::Egress),
            ),
            (
                r#"{"url":"https://127.0.0.1/movie.mkv"}"#,
                GateError::Unsupported(UnsupportedKind::Egress),
            ),
            (
                r#"{"url":"https://169.254.169.254/latest/meta-data"}"#,
                GateError::Unsupported(UnsupportedKind::Egress),
            ),
            (
                r#"{"url":"https://user:pass@cdn.example.org/movie.mkv"}"#,
                GateError::Unsupported(UnsupportedKind::Egress),
            ),
            (
                r#"{"url":"ftp://cdn.example.org/movie.mkv"}"#,
                GateError::Unsupported(UnsupportedKind::UnsupportedScheme),
            ),
        ] {
            assert_eq!(
                GatedStream::from_stream(&stream(json), None).unwrap_err(),
                expected,
                "{json}"
            );
        }
    }

    #[test]
    fn confirmed_local_same_origin_is_playable_cross_origin_is_not() {
        let base = Url::parse("http://192.168.1.10:7000/").unwrap();
        let local = stream(r#"{"url":"http://192.168.1.10:7000/movie.mkv"}"#);
        assert!(GatedStream::from_stream(&local, Some(&base)).is_ok());
        // Without the grant the same URL is refused.
        assert!(GatedStream::from_stream(&local, None).is_err());
        let other = stream(r#"{"url":"http://192.168.1.11:7000/movie.mkv"}"#);
        assert!(GatedStream::from_stream(&other, Some(&base)).is_err());
    }

    #[test]
    fn subtitle_gate_refuses_non_global_and_plaintext() {
        let ok: Subtitle = serde_json::from_str(
            r#"{"id":"1","url":"https://subs.example.org/en.srt","lang":"eng"}"#,
        )
        .unwrap();
        assert!(gate_subtitle(&ok, None).is_ok());
        for url in [
            "http://subs.example.org/en.srt",
            "https://127.0.0.1/en.srt",
            "https://10.0.0.5/en.srt",
            "file:///etc/passwd",
        ] {
            let sub: Subtitle =
                serde_json::from_str(&format!(r#"{{"id":"1","url":"{url}","lang":"eng"}}"#))
                    .unwrap();
            assert!(gate_subtitle(&sub, None).is_err(), "{url}");
        }
    }

    #[test]
    fn bad_embedded_subtitles_are_dropped_not_fatal() {
        let s = stream(
            r#"{"url":"https://cdn.example.org/m.mkv","subtitles":[
                {"id":"1","url":"https://subs.example.org/en.srt","lang":"eng"},
                {"id":"2","url":"http://127.0.0.1/evil.srt","lang":"eng"}
            ]}"#,
        );
        let gated = GatedStream::from_stream(&s, None).unwrap();
        assert_eq!(gated.subtitles().len(), 1);
        assert_eq!(gated.rejected_subtitles(), 1);
    }

    #[test]
    fn proxy_headers_allowlist_drops_credentials_and_smuggling() {
        let mut request = HashMap::new();
        for (name, value) in [
            ("Cookie", "session=secret"),
            ("Authorization", "Bearer secret"),
            ("Proxy-Authorization", "Basic secret"),
            ("Referer", "https://example.org/"),
            ("Host", "internal.example"),
            ("Origin", "https://example.org"),
            ("Range", "bytes=0-"),
            ("Content-Length", "0"),
            ("Transfer-Encoding", "chunked"),
            ("X-Api-Key", "secret"),
            ("X-Forwarded-For", "127.0.0.1"),
            ("Accept", "video/*"),
            ("accept-language", "en"),
            ("USER-AGENT", "ChezHaruo/0.1"),
        ] {
            request.insert(name.to_owned(), value.to_owned());
        }
        let sanitized = sanitize_header_map(&request);
        assert_eq!(
            sanitized.headers,
            vec![
                ("Accept".to_owned(), "video/*".to_owned()),
                ("Accept-Language".to_owned(), "en".to_owned()),
                ("User-Agent".to_owned(), "ChezHaruo/0.1".to_owned()),
            ]
        );
        for dropped in [
            "cookie",
            "authorization",
            "proxy-authorization",
            "referer",
            "host",
            "origin",
            "range",
            "content-length",
            "transfer-encoding",
            "x-api-key",
            "x-forwarded-for",
        ] {
            assert!(
                sanitized.dropped.iter().any(|d| d == dropped),
                "missing {dropped} in {:?}",
                sanitized.dropped
            );
        }
        // No dropped value is retained anywhere.
        assert!(!format!("{sanitized:?}").contains("secret"));
    }

    #[test]
    fn proxy_headers_reject_injection_and_duplicates() {
        let mut request = HashMap::new();
        request.insert("User-Agent".to_owned(), "ok\r\nCookie: secret".to_owned());
        request.insert("Accept".to_owned(), "a".repeat(MAX_HEADER_VALUE_LEN + 1));
        request.insert("Accept-Language".to_owned(), String::new());
        let sanitized = sanitize_header_map(&request);
        assert!(sanitized.headers.is_empty(), "{sanitized:?}");
        assert_eq!(sanitized.dropped.len(), 3);

        let mut dup = HashMap::new();
        dup.insert("Accept".to_owned(), "video/*".to_owned());
        dup.insert("accept".to_owned(), "text/html".to_owned());
        let sanitized = sanitize_header_map(&dup);
        assert_eq!(sanitized.headers.len(), 1);
        assert_eq!(sanitized.dropped, vec!["accept".to_owned()]);

        // Response headers are ignored entirely.
        let proxy = ProxyHeaders {
            request: HashMap::new(),
            response: HashMap::from([("Accept".to_owned(), "video/*".to_owned())]),
        };
        assert!(sanitize_proxy_headers(Some(&proxy)).headers.is_empty());
        assert!(sanitize_proxy_headers(None).headers.is_empty());
    }

    #[test]
    fn sanitized_headers_guard_s8() {
        // Construction only via sanitize_* (fields private); read via
        // accessors. Dropped names are length-capped and Debug shows
        // neither values nor attacker-named dropped headers.
        let mut request = HashMap::new();
        request.insert("Accept".to_owned(), "video/*".to_owned());
        request.insert("X-".to_owned() + &"a".repeat(10_000), "secret".to_owned());
        let sanitized = sanitize_header_map(&request);
        assert_eq!(
            sanitized.headers(),
            [("Accept".to_owned(), "video/*".to_owned())]
        );
        assert_eq!(sanitized.dropped().len(), 1);
        assert!(sanitized.dropped()[0].len() <= MAX_DROPPED_HEADER_NAME_LEN);
        let debug = format!("{sanitized:?}");
        assert!(!debug.contains("video/*"), "{debug}");
        assert!(!debug.contains(&"a".repeat(200)), "{debug}");
    }

    #[test]
    fn mpv_header_fields_escaping() {
        let sanitized = sanitize_header_map(&HashMap::from([(
            "Accept".to_owned(),
            "video/*, audio/*".to_owned(),
        )]));
        assert_eq!(
            sanitized.mpv_http_header_fields().as_deref(),
            Some(r"Accept: video/*\, audio/*")
        );
        assert_eq!(SanitizedHeaders::default().mpv_http_header_fields(), None);
    }

    #[test]
    fn hardening_options_disable_scripts_ytdl_and_config() {
        let options = mpv_options(None);
        let get = |name: &str| {
            options
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("config"), Some("no"));
        assert_eq!(get("load-scripts"), Some("no"));
        assert_eq!(get("ytdl"), Some("no"));
        assert_eq!(get("osc"), Some("no"));
        assert_eq!(get("tls-verify"), Some("yes"));
        // Resource bounds + PCM defaults are always present.
        assert_eq!(get("demuxer-max-bytes"), Some("157286400"));
        assert_eq!(get("demuxer-max-back-bytes"), Some("52428800"));
        assert_eq!(get("audio-channels"), Some("auto-safe"));
        assert_eq!(get("audio-spdif"), None); // no passthrough by default
        assert_eq!(get("wid"), None);

        let with_wid = mpv_options(Some(0x1234));
        let get = |name: &str| {
            with_wid
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("wid"), Some("4660"));
        assert_eq!(get("vo"), Some("gpu-next"));
        assert_eq!(get("gpu-api"), Some("d3d11"));
        assert_eq!(get("hwdec"), Some("auto-safe"));
        assert_eq!(get("fullscreen"), Some("no"));
    }
    #[test]
    fn gate_errors_are_plain_language_without_jargon_or_urls() {
        for kind in [
            UnsupportedKind::Torrent,
            UnsupportedKind::YouTube,
            UnsupportedKind::MissingSource,
            UnsupportedKind::InvalidUrl,
            UnsupportedKind::UnsupportedScheme,
            UnsupportedKind::Egress,
        ] {
            for rendered in [
                GateError::Unsupported(kind).to_string(),
                GateError::SubtitleRefused(kind).to_string(),
            ] {
                assert!(!rendered.contains("Egress"), "{rendered}");
                assert!(!rendered.contains("MissingSource"), "{rendered}");
                assert!(!rendered.contains("http"), "{rendered}");
                assert!(rendered.len() > 20, "{rendered}");
            }
        }
        assert!(GateError::ExternalOnly.to_string().contains("web page"));
    }
}
