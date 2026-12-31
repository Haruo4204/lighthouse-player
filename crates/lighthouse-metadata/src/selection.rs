//! Automatic stream/subtitle selection (AGG-01…AGG-06): pure,
//! deterministic policy over already-gated [`ResolvedStream`] /
//! [`ResolvedSubtitle`] values. Nothing here fetches, gates, or
//! re-keys anything; egress and identity were settled upstream.
//!
//! - Provenance (AGG-01): every attribute carries where it came
//!   from — structured field, parsed label, embedded subtitle list,
//!   or honestly [`Provenance::Unknown`]. Unknown is never silently
//!   defaulted (no unknown→720p): it scores neutrally and is named
//!   as unknown in reasons.
//! - Ranking (AGG-03): hard exclusions only from explicit
//!   preferences (quality cap, declared codec support) and only
//!   when the attribute is actually known; everything else is an
//!   explainable score whose components are returned as reasons.
//!   Ties break on stream content (addon, host, label, URL hash,
//!   then every remaining identity field), never arrival order, so
//!   permuted addon responses rank identically.
//! - One pick (AGG-04): [`recommend`] returns the top-ranked
//!   non-excluded stream with a one-line why built from the same
//!   score components. It is always rank row #1 of [`rank_streams`]
//!   among non-excluded streams.
//! - Dedup groups (AGG-02): [`group_streams`] groups exact-URL and
//!   file-equivalent duplicates, keeps alternates as an ordered
//!   fallback group with provenance, and never merges
//!   near-duplicates (same label, different file).
//! - Fallback (AGG-06): [`plan_fallback`] plans at most
//!   [`MAX_FALLBACK_ATTEMPTS`] total attempts with per-addon/host
//!   diversity and attribution, preserving position (rewound 3 s
//!   past 5 s) and audio/subtitle language preferences. A
//!   hand-picked stream sets `requires_confirmation` — the caller
//!   must ask before switching; only auto-selected streams may
//!   advance silently. [`FallbackBudget`] bounds execution: the
//!   [`FALLBACK_BUDGET`] clock starts at the first failure of a
//!   sequence (never at playback start, so successful playback
//!   and confirmation think-time consume nothing), a stuck-
//!   loading attempt budgets out, and total attempts are capped.
//!   Stream identity for dedup/fallback is URL + hashed request
//!   proxy headers (SEL-3): the same URL with different
//!   credentials is a distinct playable variant.
//! - Incremental merge (AGG-05): [`merge_late_streams`] appends
//!   late results below the frozen list; the frozen prefix —
//!   including the recommended pick and anything under focus —
//!   never reorders.
//! - Subtitles (SUB-04/AUD-01): [`rank_subtitles`] ranks by
//!   separate subtitle-language preference, distinguishes
//!   forced/SDH/commentary, canonicalizes language codes
//!   (`en` ≡ `eng`), and marks duplicates instead of discarding
//!   them.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crate::image_cache::sha256_hex;
use crate::streams::{parse_hints, ResolvedStream, ResolvedSubtitle, Seekability, StreamBadge};

// ---- Preferences ---------------------------------------------------------

/// How HDR/Dolby Vision labels affect selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HdrPreference {
    /// No bonus or penalty.
    #[default]
    Any,
    /// HDR-capable display: prefer HDR/DV when labelled.
    Prefer,
    /// SDR display / tone-mapping problems: avoid HDR/DV labels.
    /// A penalty, not a hard exclusion — an HDR stream may still
    /// carry an SDR-compatible base layer, and the label is a
    /// parsed hint, not a fact.
    Avoid,
}

/// Explicit user/device preferences for automatic selection.
/// Defaults are neutral: no cap, no language preference, any HDR,
/// any codec, camera copies avoided.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StreamPreferences {
    /// Hard quality cap in vertical pixels (e.g. `Some(1080)`).
    /// Only streams with a *known* resolution above the cap are
    /// excluded; unknown resolution stays eligible.
    pub max_resolution: Option<u16>,
    /// Display height, when known: resolution above it earns no
    /// extra credit and a small waste penalty.
    pub display_resolution: Option<u16>,
    /// Ordered preferred audio languages (any ISO 639 form:
    /// `ar`, `ara`, `Arabic`). Matched against language tokens
    /// parsed from the stream label; absence is unknown, not a
    /// mismatch.
    pub preferred_audio_languages: Vec<String>,
    /// Ordered preferred subtitle languages, separate from audio
    /// (AUD-01). Matched against gate-passed embedded subtitles.
    pub preferred_subtitle_languages: Vec<String>,
    pub hdr: HdrPreference,
    /// Video codecs the device can decode (e.g. `["AV1", "HEVC",
    /// "H.264"]`, case-insensitive). Empty means "no declared
    /// restriction". A stream with a *known* codec outside the
    /// list is excluded; unknown codec stays eligible.
    pub supported_video_codecs: Vec<String>,
    /// Rank camera copies (CAM/HDCAM/TELESYNC/HDTS) below
    /// everything else. Still recommendable when nothing else
    /// exists, with the reason stated.
    pub avoid_camera_copies: bool,
}

impl StreamPreferences {
    pub fn new() -> Self {
        Self {
            avoid_camera_copies: true,
            ..Self::default()
        }
    }
}

// ---- Attributes with provenance (AGG-01) ---------------------------------

/// Where an attribute value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provenance {
    /// A structured protocol field (e.g. `videoSize`).
    Structured,
    /// Parsed conservatively from the addon's free-text label.
    ParsedLabel,
    /// From the stream's gate-passed embedded subtitle list.
    Embedded,
    /// Not known. Never defaulted.
    Unknown,
}

/// A value plus its provenance; `value` is `None` exactly when
/// provenance is [`Provenance::Unknown`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attributed<T> {
    pub value: Option<T>,
    pub provenance: Provenance,
}

impl<T> Attributed<T> {
    fn unknown() -> Self {
        Self {
            value: None,
            provenance: Provenance::Unknown,
        }
    }
    fn known(value: T, provenance: Provenance) -> Self {
        Self {
            value: Some(value),
            provenance,
        }
    }
}

/// HDR flavour claimed by the label, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrKind {
    Hdr,
    Hdr10Plus,
    DolbyVision,
}

impl HdrKind {
    /// Preference strength when a label claims several HDR
    /// flavours at once: DV > HDR10+ > plain HDR (CB-7).
    fn strength(self) -> u8 {
        match self {
            Self::Hdr => 1,
            Self::Hdr10Plus => 2,
            Self::DolbyVision => 3,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Hdr => "HDR",
            Self::Hdr10Plus => "HDR10+",
            Self::DolbyVision => "Dolby Vision",
        }
    }
}

/// Typed, provenance-carrying view of one stream's label/fields.
/// The raw name/title remain on the [`ResolvedStream`] itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamAttributes {
    pub resolution: Attributed<u16>,
    pub video_codec: Attributed<String>,
    pub hdr: Attributed<HdrKind>,
    pub audio_format: Attributed<String>,
    /// Canonical language codes parsed from the label.
    pub audio_languages: Vec<String>,
    pub audio_languages_provenance: Provenance,
    /// Canonical language codes of embedded subtitles.
    pub subtitle_languages: Vec<String>,
    pub subtitle_languages_provenance: Provenance,
    pub size_bytes: Attributed<u64>,
    pub camera_copy: bool,
    /// Source-quality hint score (REMUX > BluRay > WEB-DL > …).
    pub source_quality: i32,
}

/// Most of each label field (name, title) scanned for attributes.
/// Labels are addon-controlled and may be salvage-sized (256 KB);
/// real quality/language tokens sit at the front, so scanning past
/// this only buys attacker-priced work on the picker path (SEL-12).
/// Tokens beyond the cap stay honestly unknown, never guessed.
const MAX_LABEL_SCAN_BYTES: usize = 4096;

/// The scannable prefix of a label field: at most
/// [`MAX_LABEL_SCAN_BYTES`], with a token straddling the cap
/// dropped whole — a truncated `CAMERA` must not read as `CAM`.
fn bounded_label(text: Option<&str>) -> &str {
    let text = text.unwrap_or_default();
    if text.len() <= MAX_LABEL_SCAN_BYTES {
        return text;
    }
    let mut cut = MAX_LABEL_SCAN_BYTES;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let prefix = &text[..cut];
    // Drop the trailing token run (ASCII alphanumerics / `+`, the
    // token alphabet of both label parsers): it may be truncated.
    match prefix
        .char_indices()
        .rev()
        .find(|(_, c)| !c.is_ascii_alphanumeric() && *c != '+')
    {
        Some((index, separator)) => &prefix[..index + separator.len_utf8()],
        None => "",
    }
}

/// Canonical video-codec identity for support matching (SEL-7):
/// `H265`/`x265`/`HEVC`, `H.264`/`x264`/`AVC` are the same codec,
/// and surrounding whitespace/case never hard-excludes a stream.
fn canonical_codec(codec: &str) -> String {
    let compact: String = codec
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_uppercase();
    match compact.as_str() {
        "H265" | "X265" | "HEVC" => "HEVC".into(),
        "H264" | "X264" | "AVC" => "H264".into(),
        "VP9" => "VP9".into(),
        "AV1" => "AV1".into(),
        _ => compact,
    }
}

/// Badge precedence mirroring `parse_hints` (AV1 > HEVC > H.264).
fn codec_rank(codec: &str) -> u8 {
    match canonical_codec(codec).as_str() {
        "AV1" => 4,
        "HEVC" => 3,
        "VP9" => 2,
        "H264" => 1,
        _ => 0,
    }
}

fn audio_rank(format: &str) -> u8 {
    match format {
        "Atmos" => 7,
        "TrueHD" => 6,
        "DTS-HD" => 5,
        "DTS" => 4,
        "Dolby Digital+" => 3,
        "AC3" => 2,
        "AAC" => 1,
        _ => 0,
    }
}

/// Extract attributes from a gated stream. Conservative: only
/// exact-token label matches count, exactly as badge parsing does.
/// Label scanning is capped per field ([`MAX_LABEL_SCAN_BYTES`]).
pub fn stream_attributes(stream: &ResolvedStream) -> StreamAttributes {
    let hints = parse_hints(
        Some(bounded_label(stream.name.as_deref())),
        Some(bounded_label(stream.title.as_deref())),
    );
    let mut video_codec = Attributed::unknown();
    let mut hdr = Attributed::unknown();
    let mut audio_format = Attributed::unknown();
    for badge in &stream.badges {
        match badge {
            StreamBadge::VideoCodec(codec) => {
                // Deterministic precedence, never badge order
                // (SEL-7): a label claiming several codecs reads
                // the same however a producer ordered the badges.
                let wins = video_codec.value.as_deref().is_none_or(|current| {
                    (codec_rank(codec), canonical_codec(codec))
                        > (codec_rank(current), canonical_codec(current))
                });
                if wins {
                    video_codec = Attributed::known((*codec).to_owned(), Provenance::ParsedLabel);
                }
            }
            StreamBadge::Hdr | StreamBadge::Hdr10Plus | StreamBadge::DolbyVision => {
                // Strongest claim wins (DV > HDR10+ > HDR),
                // regardless of badge order: last-badge-wins let
                // [DolbyVision, Hdr] downgrade to plain HDR (CB-7).
                let claimed = match badge {
                    StreamBadge::Hdr => HdrKind::Hdr,
                    StreamBadge::Hdr10Plus => HdrKind::Hdr10Plus,
                    _ => HdrKind::DolbyVision,
                };
                if hdr
                    .value
                    .is_none_or(|current: HdrKind| claimed.strength() > current.strength())
                {
                    hdr = Attributed::known(claimed, Provenance::ParsedLabel);
                }
            }
            StreamBadge::Audio(format) => {
                let wins = audio_format.value.as_deref().is_none_or(|current| {
                    (audio_rank(format), *format) > (audio_rank(current), current)
                });
                if wins {
                    audio_format = Attributed::known((*format).to_owned(), Provenance::ParsedLabel);
                }
            }
            _ => {}
        }
    }
    let audio_languages = label_languages(stream.name.as_deref(), stream.title.as_deref());
    let mut subtitle_languages: Vec<String> = stream
        .embedded_subtitles
        .iter()
        .map(|s| canonical_language(&s.lang))
        .collect();
    subtitle_languages.sort();
    subtitle_languages.dedup();
    StreamAttributes {
        resolution: match stream.resolution {
            Some(resolution) => Attributed::known(resolution, Provenance::ParsedLabel),
            None => Attributed::unknown(),
        },
        video_codec,
        hdr,
        audio_format,
        audio_languages_provenance: if audio_languages.is_empty() {
            Provenance::Unknown
        } else {
            Provenance::ParsedLabel
        },
        audio_languages,
        subtitle_languages_provenance: if subtitle_languages.is_empty() {
            Provenance::Unknown
        } else {
            Provenance::Embedded
        },
        subtitle_languages,
        size_bytes: match stream.video_size.filter(|s| *s > 0) {
            Some(size) => Attributed::known(size, Provenance::Structured),
            None => match hints.size_bytes {
                Some(size) => Attributed::known(size, Provenance::ParsedLabel),
                None => Attributed::unknown(),
            },
        },
        camera_copy: hints.camera_copy,
        source_quality: hints.quality,
    }
}

impl ResolvedStream {
    /// Typed attributes (audio format/languages, subtitle languages,
    /// codecs, …) parsed from this stream's label and embedded
    /// subtitles, with provenance. This is the pre-playback track
    /// data the protocol provides; the actual in-file audio/subtitle
    /// track list only exists once the player probes the media.
    pub fn attributes(&self) -> StreamAttributes {
        stream_attributes(self)
    }
    /// Canonical audio language codes claimed by the label.
    pub fn audio_languages(&self) -> Vec<String> {
        self.attributes().audio_languages
    }
    /// Canonical language codes of gate-passed embedded subtitles.
    pub fn subtitle_languages(&self) -> Vec<String> {
        self.attributes().subtitle_languages
    }
}

/// Canonical ISO 639-2/T code for common language spellings
/// (`en`/`eng`/`English` → `eng`). The primary/alias table
/// mirrors `lighthouse_core::canonical_language_tag` exactly (57
/// primaries, 73 ISO 639-2 aliases incl. bibliographic variants
/// like `per`/`fre`/`chi`), as the player's `normalize_lang`
/// does: a narrower table here made stream ranking miss
/// languages core/player already recognized (I-5). Subtags are
/// dropped (`fas-IR` → `fas`); unknown codes pass through
/// trimmed/lowercased; blank becomes `und`.
pub fn canonical_language(code: &str) -> String {
    let normalized = code.trim().to_ascii_lowercase();
    let base = normalized.split(['-', '_']).next().unwrap_or_default();
    let canonical = match base {
        "en" | "eng" | "english" => "eng",
        "ar" | "ara" | "arabic" => "ara",
        "es" | "spa" | "spanish" | "castilian" => "spa",
        "fr" | "fra" | "fre" | "french" => "fra",
        "de" | "deu" | "ger" | "german" => "deu",
        "it" | "ita" | "italian" => "ita",
        "pt" | "por" | "portuguese" => "por",
        "nl" | "nld" | "dut" | "dutch" => "nld",
        "ru" | "rus" | "russian" => "rus",
        "ja" | "jpn" | "japanese" => "jpn",
        "ko" | "kor" | "korean" => "kor",
        "zh" | "zho" | "chi" | "chinese" => "zho",
        "hi" | "hin" | "hindi" => "hin",
        "ur" | "urd" | "urdu" => "urd",
        "tr" | "tur" | "turkish" => "tur",
        "fa" | "fas" | "per" | "persian" | "farsi" => "fas",
        "he" | "heb" | "hebrew" => "heb",
        "pl" | "pol" | "polish" => "pol",
        "sv" | "swe" | "swedish" => "swe",
        "da" | "dan" | "danish" => "dan",
        "no" | "nor" | "norwegian" => "nor",
        "fi" | "fin" | "finnish" => "fin",
        "id" | "ind" | "indonesian" => "ind",
        "ms" | "msa" | "may" | "malay" => "msa",
        "th" | "tha" | "thai" => "tha",
        "vi" | "vie" | "vietnamese" => "vie",
        "uk" | "ukr" | "ukrainian" => "ukr",
        "el" | "ell" | "gre" | "greek" => "ell",
        "cs" | "ces" | "cze" | "czech" => "ces",
        "bn" | "ben" | "bengali" => "ben",
        "ta" | "tam" | "tamil" => "tam",
        "te" | "tel" | "telugu" => "tel",
        "mr" | "mar" | "marathi" => "mar",
        "az" | "aze" | "azerbaijani" => "aze",
        "ka" | "kat" | "geo" | "georgian" => "kat",
        "hy" | "hye" | "arm" | "armenian" => "hye",
        "eu" | "eus" | "baq" | "basque" => "eus",
        "gl" | "glg" | "galician" => "glg",
        "ca" | "cat" | "catalan" => "cat",
        "hr" | "hrv" | "croatian" => "hrv",
        "sr" | "srp" | "serbian" => "srp",
        "bg" | "bul" | "bulgarian" => "bul",
        "mk" | "mkd" | "mac" | "macedonian" => "mkd",
        "sk" | "slk" | "slo" | "slovak" => "slk",
        "sl" | "slv" | "slovenian" => "slv",
        "lt" | "lit" | "lithuanian" => "lit",
        "lv" | "lav" | "latvian" => "lav",
        "et" | "est" | "estonian" => "est",
        "hu" | "hun" | "hungarian" => "hun",
        "ro" | "ron" | "rum" | "romanian" => "ron",
        "is" | "isl" | "ice" | "icelandic" => "isl",
        "ga" | "gle" | "irish" => "gle",
        "cy" | "cym" | "wel" | "welsh" => "cym",
        "be" | "bel" | "belarusian" => "bel",
        "ps" | "pus" | "pashto" => "pus",
        "sd" | "snd" | "sindhi" => "snd",
        "ku" | "kur" | "kurdish" => "kur",
        "" => "und",
        other => other,
    };
    canonical.to_owned()
}

/// Audio language tokens in a label, canonicalized. Exact-token
/// only: `ENG` counts, a substring inside another word does not.
/// A language named as subtitles (`Arabic subtitles`, `ENG SUBS`,
/// `Subtitles: Arabic`, a list such as `Arabic and English
/// subtitles`) is not audio (CB-4/AUD-01): that occurrence is
/// dropped, so the language stays unknown rather than earning the
/// audio bonus. An explicit `Arabic audio`/`Arabic dub` occurrence
/// still counts, even next to a subtitle mention.
fn label_languages(name: Option<&str>, title: Option<&str>) -> Vec<String> {
    // Canonical code for a language token, `None` for anything else.
    fn language_token(token: &str) -> Option<&'static str> {
        Some(match token {
            "ENG" | "ENGLISH" | "EN" => "eng",
            "ARA" | "ARABIC" | "AR" => "ara",
            "SPA" | "SPANISH" => "spa",
            "FRA" | "FRENCH" => "fra",
            "DEU" | "GERMAN" => "deu",
            "ITA" | "ITALIAN" => "ita",
            "POR" | "PORTUGUESE" => "por",
            "NLD" | "DUTCH" => "nld",
            "RUS" | "RUSSIAN" => "rus",
            "JPN" | "JAPANESE" => "jpn",
            "KOR" | "KOREAN" => "kor",
            "ZHO" | "CHINESE" => "zho",
            "HIN" | "HINDI" => "hin",
            "URD" | "URDU" => "urd",
            "TUR" | "TURKISH" => "tur",
            "FAS" | "PERSIAN" => "fas",
            "HEB" | "HEBREW" => "heb",
            "POL" | "POLISH" => "pol",
            "SWE" | "SWEDISH" => "swe",
            "DAN" | "DANISH" => "dan",
            "NOR" | "NORWEGIAN" => "nor",
            "FIN" | "FINNISH" => "fin",
            "IND" | "INDONESIAN" => "ind",
            "MSA" | "MALAY" => "msa",
            "THA" | "THAI" => "tha",
            "VIE" | "VIETNAMESE" => "vie",
            "UKR" | "UKRAINIAN" => "ukr",
            "ELL" | "GREEK" => "ell",
            "CES" | "CZECH" => "ces",
            "BEN" | "BENGALI" => "ben",
            "TAM" | "TAMIL" => "tam",
            "TEL" | "TELUGU" => "tel",
            "MAR" | "MARATHI" => "mar",
            "AZE" | "AZERBAIJANI" => "aze",
            "KAT" | "GEORGIAN" => "kat",
            "HYE" | "ARMENIAN" => "hye",
            "EUS" | "BASQUE" => "eus",
            "GLG" | "GALICIAN" => "glg",
            "CAT" | "CATALAN" => "cat",
            "HRV" | "CROATIAN" => "hrv",
            "SRP" | "SERBIAN" => "srp",
            "BUL" | "BULGARIAN" => "bul",
            "MKD" | "MACEDONIAN" => "mkd",
            "SLK" | "SLOVAK" => "slk",
            "SLV" | "SLOVENIAN" => "slv",
            "LIT" | "LITHUANIAN" => "lit",
            "LAV" | "LATVIAN" => "lav",
            "EST" | "ESTONIAN" => "est",
            "HUN" | "HUNGARIAN" => "hun",
            "RON" | "ROMANIAN" => "ron",
            "ISL" | "ICELANDIC" => "isl",
            "GLE" | "IRISH" => "gle",
            "CYM" | "WELSH" => "cym",
            "BEL" | "BELARUSIAN" => "bel",
            "PUS" | "PASHTO" => "pus",
            "SND" | "SINDHI" => "snd",
            "KUR" | "KURDISH" => "kur",
            _ => return None,
        })
    }
    fn is_subtitle_marker(token: &str) -> bool {
        matches!(
            token,
            "SUB"
                | "SUBS"
                | "SUBTITLE"
                | "SUBTITLES"
                | "SUBBED"
                | "SUBTITLED"
                | "HARDSUB"
                | "HARDSUBS"
                | "CAPTION"
                | "CAPTIONS"
                | "CAPTIONED"
                | "CC"
                | "SDH"
                | "FORCED"
        )
    }

    // Bounded per field (SEL-12): the scan below is linear in the
    // capped prefix, however large the addon label really is.
    let text = format!("{} {}", bounded_label(name), bounded_label(title)).to_ascii_uppercase();
    let tokens: Vec<&str> = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    let is_language = |token: &str| language_token(token).is_some();

    // Subtitle context spans a whole language list, so resolving it
    // per token by rescanning the run is quadratic on a label like
    // `ENG AND ENG AND …` (SEL-12). Precompute, in one pass each
    // way, the nearest token outside the run: `after[i]` is the
    // first index > i that is not a language/`AND` (the token a
    // forward scan from i would land on), `before[i]` the first
    // index < i that is not a language/`AND`/`IN` (where a backward
    // scan would land). Semantics are unchanged.
    let mut after = vec![tokens.len(); tokens.len()];
    let mut next_outside = tokens.len();
    for index in (0..tokens.len()).rev() {
        after[index] = next_outside;
        if !is_language(tokens[index]) && tokens[index] != "AND" {
            next_outside = index;
        }
    }
    let mut before = vec![None; tokens.len()];
    let mut prev_outside = None;
    for index in 0..tokens.len() {
        before[index] = prev_outside;
        if !is_language(tokens[index]) && !matches!(tokens[index], "AND" | "IN") {
            prev_outside = Some(index);
        }
    }

    let mut found: Vec<String> = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let Some(canonical) = language_token(token) else {
            continue;
        };
        // `Arabic audio` is explicit even beside a subtitle claim
        // (`English subtitles Arabic audio`).
        let explicit_audio = tokens
            .get(index + 1)
            .is_some_and(|next| matches!(*next, "AUDIO" | "DUB" | "DUBBED"));
        if !explicit_audio {
            // Subtitle context after the token, allowing a language
            // list: `Arabic subtitles`, `Arabic and English subs`.
            // …or before it: `Subtitles: Arabic`, `Subs Arabic English`.
            let subtitle_context = tokens
                .get(after[index])
                .is_some_and(|next| is_subtitle_marker(next))
                || before[index].is_some_and(|prev| is_subtitle_marker(tokens[prev]));
            if subtitle_context {
                continue;
            }
        }
        if !found.iter().any(|seen| seen == canonical) {
            found.push(canonical.to_owned());
        }
    }
    found
}

fn language_name(code: &str) -> String {
    match code {
        "eng" => "English".into(),
        "ara" => "Arabic".into(),
        "spa" => "Spanish".into(),
        "fra" => "French".into(),
        "deu" => "German".into(),
        "ita" => "Italian".into(),
        "por" => "Portuguese".into(),
        "nld" => "Dutch".into(),
        "rus" => "Russian".into(),
        "jpn" => "Japanese".into(),
        "kor" => "Korean".into(),
        "zho" => "Chinese".into(),
        "hin" => "Hindi".into(),
        "urd" => "Urdu".into(),
        "tur" => "Turkish".into(),
        "fas" => "Persian".into(),
        "heb" => "Hebrew".into(),
        "pol" => "Polish".into(),
        "swe" => "Swedish".into(),
        "dan" => "Danish".into(),
        "nor" => "Norwegian".into(),
        "fin" => "Finnish".into(),
        "ind" => "Indonesian".into(),
        "msa" => "Malay".into(),
        "tha" => "Thai".into(),
        "vie" => "Vietnamese".into(),
        "ukr" => "Ukrainian".into(),
        "ell" => "Greek".into(),
        "ces" => "Czech".into(),
        "ben" => "Bengali".into(),
        "tam" => "Tamil".into(),
        "tel" => "Telugu".into(),
        "mar" => "Marathi".into(),
        "aze" => "Azerbaijani".into(),
        "kat" => "Georgian".into(),
        "hye" => "Armenian".into(),
        "eus" => "Basque".into(),
        "glg" => "Galician".into(),
        "cat" => "Catalan".into(),
        "hrv" => "Croatian".into(),
        "srp" => "Serbian".into(),
        "bul" => "Bulgarian".into(),
        "mkd" => "Macedonian".into(),
        "slk" => "Slovak".into(),
        "slv" => "Slovenian".into(),
        "lit" => "Lithuanian".into(),
        "lav" => "Latvian".into(),
        "est" => "Estonian".into(),
        "hun" => "Hungarian".into(),
        "ron" => "Romanian".into(),
        "isl" => "Icelandic".into(),
        "gle" => "Irish".into(),
        "cym" => "Welsh".into(),
        "bel" => "Belarusian".into(),
        "pus" => "Pashto".into(),
        "snd" => "Sindhi".into(),
        "kur" => "Kurdish".into(),
        other => other.to_ascii_uppercase(),
    }
}

// ---- Scoring / ranking (AGG-03) ------------------------------------------

/// One explainable score component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionReason {
    pub points: i32,
    pub text: String,
}

/// Why a stream is hard-excluded by an explicit preference.
/// Only ever produced from known attributes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExcludedReason {
    OverQualityCap { resolution: u16, cap: u16 },
    UnsupportedCodec { codec: String },
}

impl ExcludedReason {
    pub fn label(&self) -> String {
        match self {
            Self::OverQualityCap { resolution, cap } => {
                format!("{resolution}p is above your {cap}p cap")
            }
            Self::UnsupportedCodec { codec } => {
                format!("{codec} is not supported on this device")
            }
        }
    }
}

/// One stream scored under a preference set. `index` refers to
/// the caller's slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScoredStream {
    pub index: usize,
    pub score: i32,
    pub excluded: Option<ExcludedReason>,
    /// Score components, largest absolute contribution first.
    pub reasons: Vec<SelectionReason>,
}

/// Language-preference bonus: decays with position but floors
/// at a small positive (a matched preference is never a penalty)
/// and cannot overflow for arbitrarily long preference lists.
/// Distinct corroborating addons, excluding self and duplicates
/// (SEL-9): `also_from = [self, self, self]` earns nothing.
fn distinct_others(addon_id: &str, also_from: &[String]) -> usize {
    let mut seen: Vec<&str> = Vec::new();
    for other in also_from {
        if other != addon_id && !seen.contains(&other.as_str()) {
            seen.push(other);
        }
    }
    seen.len()
}

/// `also_from` normalized for tie keys: sorted, deduped, self
/// removed, so attribution order never decides rank (SEL-9).
fn normalized_others<'a>(addon_id: &str, also_from: &'a [String]) -> Vec<BoundedLabel<'a, false>> {
    let mut others: Vec<&str> = also_from
        .iter()
        .map(String::as_str)
        .filter(|other| *other != addon_id)
        .collect();
    others.sort_unstable();
    others.dedup();
    others.into_iter().map(BoundedLabel::new).collect()
}

fn preference_bonus(base: i32, step: i32, position: usize) -> i32 {
    let decay = (step as i64).saturating_mul(position.min(10_000) as i64);
    (base as i64 - decay).clamp(10, base as i64) as i32
}

fn preference_position(preferences: &[String], languages: &[String]) -> Option<(usize, String)> {
    for (position, preference) in preferences.iter().enumerate() {
        let canonical = canonical_language(preference);
        // `und` is unknown, not a language: a blank preference or
        // a blank embedded track must never earn the bonus.
        if canonical != "und" && languages.contains(&canonical) {
            return Some((position, canonical));
        }
    }
    None
}

fn score_stream(
    index: usize,
    stream: &ResolvedStream,
    preferences: &StreamPreferences,
) -> ScoredStream {
    let attributes = stream_attributes(stream);
    let mut reasons: Vec<SelectionReason> = Vec::new();
    let mut add = |points: i32, text: String| {
        if points != 0 {
            reasons.push(SelectionReason { points, text });
        }
    };

    // Hard exclusions: explicit preference + known attribute only.
    if let (Some(cap), Some(resolution)) = (preferences.max_resolution, attributes.resolution.value)
    {
        if resolution > cap {
            return ScoredStream {
                index,
                score: i32::MIN / 2,
                excluded: Some(ExcludedReason::OverQualityCap { resolution, cap }),
                reasons,
            };
        }
    }
    if !preferences.supported_video_codecs.is_empty() {
        if let Some(codec) = &attributes.video_codec.value {
            let supported = preferences
                .supported_video_codecs
                .iter()
                .any(|c| canonical_codec(c) == canonical_codec(codec));
            if !supported {
                return ScoredStream {
                    index,
                    score: i32::MIN / 2,
                    excluded: Some(ExcludedReason::UnsupportedCodec {
                        codec: codec.clone(),
                    }),
                    reasons,
                };
            }
            add(40, format!("{codec} — supported on this device"));
        }
    }

    // Audio language (separate from subtitles, AUD-01).
    if let Some((position, language)) = preference_position(
        &preferences.preferred_audio_languages,
        &attributes.audio_languages,
    ) {
        add(
            preference_bonus(400, 80, position),
            format!("{} audio", language_name(&language)),
        );
    }
    // Subtitle language via embedded tracks.
    if let Some((position, language)) = preference_position(
        &preferences.preferred_subtitle_languages,
        &attributes.subtitle_languages,
    ) {
        add(
            preference_bonus(250, 50, position),
            format!("{} subtitles included", language_name(&language)),
        );
    }

    // Resolution: credit up to the display/cap ceiling; unknown
    // is neutral-low, never assumed.
    match attributes.resolution.value {
        Some(resolution) => {
            let ceiling = preferences
                .display_resolution
                .or(preferences.max_resolution)
                .unwrap_or(2160)
                .max(1);
            let credited = resolution.min(ceiling);
            add(
                credited as i32 * 200 / 2160,
                if resolution >= 2160 {
                    "4K".into()
                } else {
                    format!("{resolution}p")
                },
            );
            if resolution > ceiling {
                add(
                    -(((resolution - ceiling) as i32) / 20).min(30),
                    format!("above your {ceiling}p display — extra bitrate"),
                );
            }
        }
        None => add(40, "resolution not labelled".into()),
    }

    // Source quality hint + camera copies.
    if attributes.camera_copy {
        if preferences.avoid_camera_copies {
            add(-400, "camera copy (CAM/TS)".into());
        }
    } else if attributes.source_quality > 0 {
        add(
            attributes.source_quality * 2,
            format!("source quality hint {}", attributes.source_quality),
        );
    }

    // HDR preference.
    if let Some(hdr) = attributes.hdr.value {
        match preferences.hdr {
            HdrPreference::Prefer => add(
                if hdr == HdrKind::Hdr { 60 } else { 80 },
                hdr.label().into(),
            ),
            HdrPreference::Avoid => add(
                if hdr == HdrKind::DolbyVision {
                    -120
                } else {
                    -80
                },
                format!("{} — your display prefers SDR", hdr.label()),
            ),
            HdrPreference::Any => {}
        }
    }

    if let Some(format) = &attributes.audio_format.value {
        add(15, format.clone());
    }
    let corroboration = distinct_others(&stream.addon_id, &stream.also_from);
    if corroboration > 0 {
        add(
            (5 * corroboration as i32).min(15),
            format!(
                "also offered by {corroboration} other addon{}",
                if corroboration == 1 { "" } else { "s" }
            ),
        );
    }

    reasons.sort_by_key(|reason| std::cmp::Reverse(reason.points.abs()));
    ScoredStream {
        index,
        score: reasons.iter().map(|reason| reason.points).sum(),
        excluded: None,
        reasons,
    }
}

/// Borrowed, bounded view of a tie-key string field (SEL-12):
/// at most the first [`MAX_LABEL_SCAN_BYTES`] bytes are compared
/// — the same cap label scanning uses — then the full length, so
/// a salvage-sized (256 KB) name/title is neither cloned nor
/// fully compared per ranking. Byte-prefix comparison is exact
/// for every difference inside the cap (including the
/// shorter-is-a-prefix case, where the length is never reached);
/// labels differing only beyond the cap compare by length, then
/// fall through to the next tie-key field instead of deciding
/// order on attacker-priced bytes. `LOWER` compares ASCII-
/// lowercased, matching the historical `to_ascii_lowercase`
/// display-name key without allocating it.
struct BoundedLabel<'a, const LOWER: bool> {
    prefix: &'a [u8],
    len: usize,
}

impl<'a, const LOWER: bool> BoundedLabel<'a, LOWER> {
    fn new(text: &'a str) -> Self {
        let bytes = text.as_bytes();
        Self {
            prefix: &bytes[..bytes.len().min(MAX_LABEL_SCAN_BYTES)],
            len: bytes.len(),
        }
    }
}

impl<const LOWER: bool> PartialEq for BoundedLabel<'_, LOWER> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl<const LOWER: bool> Eq for BoundedLabel<'_, LOWER> {}

impl<const LOWER: bool> PartialOrd for BoundedLabel<'_, LOWER> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<const LOWER: bool> Ord for BoundedLabel<'_, LOWER> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let prefix_order = if LOWER && self.prefix != other.prefix {
            self.prefix
                .iter()
                .map(u8::to_ascii_lowercase)
                .cmp(other.prefix.iter().map(u8::to_ascii_lowercase))
        } else {
            self.prefix.cmp(other.prefix)
        };
        prefix_order.then_with(|| self.len.cmp(&other.len))
    }
}

/// Deterministic content tie-break (AGG-03/CB-6): addon, host,
/// label, and URL hash first (the historical order), then every
/// remaining identity field, so two streams that collide on the
/// leading keys but differ anywhere else — filename, size, title,
/// embedded subtitles, proxy headers (hashed, never exposed) —
/// still rank by content, never arrival order. String fields are
/// borrowed [`BoundedLabel`]s (SEL-12): order inside the compared
/// prefix is unchanged, and only streams identical in every field
/// within those bounds tie — those are interchangeable.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct StreamTieKey<'a> {
    addon_id: BoundedLabel<'a, false>,
    host: BoundedLabel<'a, false>,
    display_name: BoundedLabel<'a, true>,
    url_hash: String,
    addon_name: BoundedLabel<'a, false>,
    also_from: Vec<BoundedLabel<'a, false>>,
    name: Option<BoundedLabel<'a, false>>,
    title: Option<BoundedLabel<'a, false>>,
    description: Option<BoundedLabel<'a, false>>,
    resolution: Option<u16>,
    badges: Vec<(&'static str, BoundedLabel<'a, false>)>,
    seekability: u8,
    binge_group: Option<BoundedLabel<'a, false>>,
    filename: Option<BoundedLabel<'a, false>>,
    video_hash: Option<BoundedLabel<'a, false>>,
    video_size: Option<u64>,
    not_web_ready: bool,
    proxy_headers_hash: Option<String>,
    embedded_subtitles: Vec<SubtitleTieKey<'a>>,
    rejected_embedded_subtitles: usize,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct SubtitleTieKey<'a> {
    addon_id: BoundedLabel<'a, false>,
    id: BoundedLabel<'a, false>,
    url_hash: String,
    addon_name: BoundedLabel<'a, false>,
    also_from: Vec<BoundedLabel<'a, false>>,
    lang: BoundedLabel<'a, false>,
    label: Option<BoundedLabel<'a, false>>,
    encoding: Option<BoundedLabel<'a, false>>,
    fps_milli: Option<u32>,
    release_name: Option<BoundedLabel<'a, false>>,
    subtitle_file_name: Option<BoundedLabel<'a, false>>,
}

fn subtitle_tie_key(subtitle: &ResolvedSubtitle) -> SubtitleTieKey<'_> {
    SubtitleTieKey {
        addon_id: BoundedLabel::new(&subtitle.addon_id),
        id: BoundedLabel::new(&subtitle.id),
        url_hash: sha256_hex(subtitle.url.as_str().as_bytes()),
        addon_name: BoundedLabel::new(&subtitle.addon_name),
        also_from: normalized_others(&subtitle.addon_id, &subtitle.also_from),
        lang: BoundedLabel::new(&subtitle.lang),
        label: subtitle.label.as_deref().map(BoundedLabel::new),
        encoding: subtitle.encoding.as_deref().map(BoundedLabel::new),
        fps_milli: subtitle.fps_milli,
        release_name: subtitle.release_name.as_deref().map(BoundedLabel::new),
        subtitle_file_name: subtitle
            .subtitle_file_name
            .as_deref()
            .map(BoundedLabel::new),
    }
}

/// `(prefix, label)` orders exactly like the historical formatted
/// `"{prefix}{label}"` string: prefixes are distinct and none is
/// a proper prefix of another except `hdr`/`hdr10plus`, where the
/// empty label keeps `hdr` first, as the string form did.
fn badge_tie_key(badge: &StreamBadge) -> (&'static str, BoundedLabel<'_, false>) {
    match badge {
        StreamBadge::Resolution(label) => ("resolution:", BoundedLabel::new(label)),
        StreamBadge::Hdr => ("hdr", BoundedLabel::new("")),
        StreamBadge::Hdr10Plus => ("hdr10plus", BoundedLabel::new("")),
        StreamBadge::DolbyVision => ("dolby-vision", BoundedLabel::new("")),
        StreamBadge::VideoCodec(codec) => ("video-codec:", BoundedLabel::new(codec)),
        StreamBadge::Audio(codec) => ("audio:", BoundedLabel::new(codec)),
        StreamBadge::Container(codec) => ("container:", BoundedLabel::new(codec)),
        StreamBadge::Size(label) => ("size:", BoundedLabel::new(label)),
        StreamBadge::Seekability(seekability) => {
            ("seekability:", BoundedLabel::new(seekability.label()))
        }
    }
}

fn tie_key(stream: &ResolvedStream) -> StreamTieKey<'_> {
    StreamTieKey {
        addon_id: BoundedLabel::new(&stream.addon_id),
        host: BoundedLabel::new(stream.host().unwrap_or_default()),
        display_name: BoundedLabel::new(stream.display_name()),
        url_hash: sha256_hex(stream.url.as_str().as_bytes()),
        addon_name: BoundedLabel::new(&stream.addon_name),
        also_from: normalized_others(&stream.addon_id, &stream.also_from),
        name: stream.name.as_deref().map(BoundedLabel::new),
        title: stream.title.as_deref().map(BoundedLabel::new),
        description: stream.description.as_deref().map(BoundedLabel::new),
        resolution: stream.resolution,
        badges: {
            let mut badges: Vec<_> = stream.badges.iter().map(badge_tie_key).collect();
            badges.sort();
            badges.dedup();
            badges
        },
        seekability: match stream.seekability {
            Seekability::Unknown => 0,
        },
        binge_group: stream.binge_group.as_deref().map(BoundedLabel::new),
        filename: stream.filename.as_deref().map(BoundedLabel::new),
        video_hash: stream.video_hash.as_deref().map(BoundedLabel::new),
        video_size: stream.video_size,
        not_web_ready: stream.not_web_ready,
        // Header values may be credentials: only their hash ever
        // enters the key, and the key itself is never logged.
        proxy_headers_hash: stream.proxy_headers.as_ref().map(|headers| {
            let mut entries: Vec<String> = Vec::new();
            for (scope, map) in [
                ("request", &headers.request),
                ("response", &headers.response),
            ] {
                let mut pairs: Vec<(&String, &String)> = map.iter().collect();
                pairs.sort();
                entries.extend(pairs.into_iter().map(|(name, value)| {
                    format!("{scope}:{}:{name}={}:{value}", name.len(), value.len())
                }));
            }
            sha256_hex(entries.join("\n").as_bytes())
        }),
        embedded_subtitles: {
            let mut embedded: Vec<_> = stream
                .embedded_subtitles
                .iter()
                .map(subtitle_tie_key)
                .collect();
            embedded.sort();
            embedded
        },
        rejected_embedded_subtitles: stream.rejected_embedded_subtitles,
    }
}

/// Rank every stream under `preferences`: non-excluded first by
/// score, excluded last (still listed, with the reason — never
/// silently dropped). Permuting the input permutes nothing.
pub fn rank_streams(
    streams: &[ResolvedStream],
    preferences: &StreamPreferences,
) -> Vec<ScoredStream> {
    let mut scored: Vec<ScoredStream> = streams
        .iter()
        .enumerate()
        .map(|(index, stream)| score_stream(index, stream, preferences))
        .collect();
    // Decorate-sort-undecorate: tie keys borrow bounded string
    // prefixes (SEL-12) but SHA-256 the URL, so compute each once
    // (O(n)) instead of per comparison (O(n log n) hashes,
    // F-SEL1). Comparator field order is unchanged.
    let tie_keys: Vec<_> = streams.iter().map(tie_key).collect();
    scored.sort_by(|a, b| {
        a.excluded
            .is_some()
            .cmp(&b.excluded.is_some())
            .then(b.score.cmp(&a.score))
            .then(tie_keys[a.index].cmp(&tie_keys[b.index]))
    });
    scored
}

/// The one recommended pick (AGG-04) with a one-line why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecommendedPick {
    pub index: usize,
    pub score: i32,
    /// e.g. `1080p · Arabic subtitles included · HEVC — supported
    /// on this device`. Built from the top positive score
    /// components plus every penalty component (SEL-2): a
    /// camera-copy / HDR-avoid / above-display pick says so,
    /// never presenting a penalised pick as a pure endorsement.
    pub why: String,
    /// Reasons backing `why`: at most 3 positives, then every
    /// negative (penalty) component.
    pub reasons: Vec<SelectionReason>,
}

/// Best-ranked non-excluded stream, or `None` when there is
/// nothing eligible (empty input, or everything excluded by an
/// explicit preference — inspect [`rank_streams`] for reasons).
pub fn recommend(
    streams: &[ResolvedStream],
    preferences: &StreamPreferences,
) -> Option<RecommendedPick> {
    let ranked = rank_streams(streams, preferences);
    let top = ranked
        .into_iter()
        .find(|scored| scored.excluded.is_none())?;
    // Top positives sell the pick; every penalty is appended so
    // the why never hides one (SEL-2) — a lone CAM pick must not
    // read as just `1080p`.
    let mut reasons: Vec<SelectionReason> = top
        .reasons
        .iter()
        .filter(|reason| reason.points > 0)
        .take(3)
        .cloned()
        .collect();
    let positive_count = reasons.len();
    reasons.extend(
        top.reasons
            .iter()
            .filter(|reason| reason.points < 0)
            .cloned(),
    );
    let why = if reasons.is_empty() {
        "Best available match".into()
    } else if positive_count == 0 {
        format!(
            "Best available — {}",
            reasons
                .iter()
                .map(|reason| reason.text.as_str())
                .collect::<Vec<_>>()
                .join(" · ")
        )
    } else {
        reasons
            .iter()
            .map(|reason| reason.text.as_str())
            .collect::<Vec<_>>()
            .join(" · ")
    };
    Some(RecommendedPick {
        index: top.index,
        score: top.score,
        why,
        reasons,
    })
}

/// Hash of a stream's request proxy headers, normalized the way
/// the player's gate reads them (names case-insensitive, values
/// trimmed, empty values dropped, first of a case-variant name
/// wins), or `None` when no request header survives. Response
/// headers are excluded: the gate ignores them entirely, so
/// they cannot make a stream more or less playable. Header
/// values may be credentials — only the hash ever leaves here.
fn request_headers_hash(stream: &ResolvedStream) -> Option<String> {
    let headers = stream.proxy_headers.as_ref()?;
    let mut entries: Vec<(&String, &String)> = headers.request.iter().collect();
    entries.sort_by(|a, b| {
        a.0.to_ascii_lowercase()
            .cmp(&b.0.to_ascii_lowercase())
            .then_with(|| a.0.cmp(b.0))
    });
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut normalized: Vec<String> = Vec::new();
    for (name, value) in entries {
        let value = value.trim();
        if value.is_empty() || !seen_names.insert(name.to_ascii_lowercase()) {
            continue;
        }
        let name = name.to_ascii_lowercase();
        normalized.push(format!("{}:{name}={}:{value}", name.len(), value.len()));
    }
    if normalized.is_empty() {
        None
    } else {
        Some(sha256_hex(normalized.join("\n").as_bytes()))
    }
}

/// Playable-stream identity (SEL-3): gated URL plus hashed
/// request proxy headers. URL alone is not identity — the same
/// URL with fresh credentials may authenticate where the stale
/// variant could not, so fallback/dedup must not collapse them.
fn stream_identity(stream: &ResolvedStream) -> (&str, Option<String>) {
    (stream.url.as_str(), request_headers_hash(stream))
}

// ---- Dedup groups (AGG-02) ------------------------------------------------

/// How a group's members relate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DedupTier {
    /// Identical gated URL and request proxy headers (SEL-3).
    ExactUrl,
    /// Same normalized file identity and size within tolerance —
    /// the same file via another host/addon.
    FileEquivalent,
    /// No duplicate found; near-duplicates stay unmerged here.
    Single,
}

/// One dedup group: a representative row plus retained alternates
/// (ordered best-first) with full provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamGroup {
    pub representative: usize,
    pub alternates: Vec<usize>,
    pub tier: DedupTier,
    /// Every addon that offered a member, including `also_from`
    /// attribution, sorted and deduped.
    pub addon_ids: Vec<String>,
}

fn normalized_file_key(stream: &ResolvedStream) -> Option<String> {
    let raw = stream
        .filename
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .map(|name| {
            name.rsplit_once('.')
                .map(|(stem, _)| stem)
                .unwrap_or(name)
                .to_owned()
        })
        .or_else(|| {
            stream
                .title
                .as_deref()
                .and_then(|title| title.lines().next())
                .filter(|line| !line.trim().is_empty())
                .map(str::to_owned)
        })?;
    // Unicode alphanumeric (SEL-4): ASCII-only splitting dropped
    // non-Latin title tokens entirely, colliding distinct files
    // whose names differ only in those tokens.
    let tokens: Vec<String> = raw
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect();
    if tokens.len() < 2 {
        return None;
    }
    Some(tokens.join(" "))
}

fn sizes_equivalent(a: u64, b: u64) -> bool {
    let tolerance = (a.max(b) / 100).max(2_000_000);
    a.abs_diff(b) <= tolerance
}

/// Group duplicates without discarding alternates. File
/// equivalence requires a shared normalized file key, both sizes
/// known (non-zero) and within 1%/2 MB, and compatible
/// resolution; an identical `video_hash` also groups (even
/// across filenames) under the same compatibility checks, and
/// differing hashes veto file equivalence. A same-labelled
/// different encode is a near-duplicate and stays its own row.
/// Groups are ordered by representative rank, and the partition
/// is invariant under input permutation.
pub fn group_streams(
    streams: &[ResolvedStream],
    preferences: &StreamPreferences,
) -> Vec<StreamGroup> {
    let ranked = rank_streams(streams, preferences);
    let rank_position: HashMap<usize, usize> = ranked
        .iter()
        .enumerate()
        .map(|(position, scored)| (scored.index, position))
        .collect();

    // Union-find over bucketed candidates (exact URL, file key,
    // video hash). Component video-hash is tracked so a hash
    // mismatch vetoes file-equivalence even transitively (SEL-4):
    // A(hash1)–B(no hash)–C(hash2) must not merge hash1 with hash2.
    let mut parent: Vec<usize> = (0..streams.len()).collect();
    fn find(parent: &mut [usize], mut node: usize) -> usize {
        while parent[node] != node {
            parent[node] = parent[parent[node]];
            node = parent[node];
        }
        node
    }
    fn normalized_hash(stream: &ResolvedStream) -> Option<String> {
        stream
            .video_hash
            .as_deref()
            .map(|hash| hash.trim().to_ascii_lowercase())
            .filter(|hash| !hash.is_empty())
    }
    let mut component_hash: Vec<Option<String>> = streams.iter().map(normalized_hash).collect();
    // `force` (exact URL+headers identity) unions regardless of
    // hash metadata; file/hash unions refuse a hash conflict.
    fn union(
        parent: &mut [usize],
        component_hash: &mut [Option<String>],
        a: usize,
        b: usize,
        force: bool,
    ) {
        let (root_a, root_b) = (find(parent, a), find(parent, b));
        if root_a == root_b {
            return;
        }
        if !force {
            if let (Some(hash_a), Some(hash_b)) = (&component_hash[root_a], &component_hash[root_b])
            {
                if hash_a != hash_b {
                    return;
                }
            }
        }
        if component_hash[root_a].is_none() {
            component_hash[root_a] = component_hash[root_b].take();
        }
        parent[root_b] = root_a;
    }
    fn resolution_compatible(a: &ResolvedStream, b: &ResolvedStream) -> bool {
        match (a.resolution, b.resolution) {
            (Some(ra), Some(rb)) => ra == rb,
            _ => true,
        }
    }
    let mut exact_pair = vec![false; streams.len()];
    // Bucket kinds: 0 exact identity (URL + request headers,
    // SEL-3), 1 normalized file key, 2 video hash.
    let mut buckets: HashMap<(u8, String, Option<String>), Vec<usize>> = HashMap::new();
    for (index, stream) in streams.iter().enumerate() {
        let (url, headers_hash) = stream_identity(stream);
        buckets
            .entry((0, url.to_owned(), headers_hash))
            .or_default()
            .push(index);
        if let Some(key) = normalized_file_key(stream) {
            buckets.entry((1, key, None)).or_default().push(index);
        }
        if let Some(hash) = normalized_hash(stream) {
            buckets.entry((2, hash, None)).or_default().push(index);
        }
    }
    for (key, members) in &buckets {
        match key.0 {
            0 => {
                if members.len() > 1 {
                    for &member in members {
                        exact_pair[member] = true;
                        union(&mut parent, &mut component_hash, members[0], member, true);
                    }
                }
            }
            2 => {
                // Same video hash: the strongest file identity,
                // grouping even when filenames differ — provided
                // resolution agrees and known sizes are compatible
                // (zero size is unknown, SEL-4).
                for (position, &a) in members.iter().enumerate() {
                    for &b in &members[position + 1..] {
                        let sizes_compatible = match (
                            streams[a].video_size.filter(|size| *size > 0),
                            streams[b].video_size.filter(|size| *size > 0),
                        ) {
                            (Some(size_a), Some(size_b)) => sizes_equivalent(size_a, size_b),
                            _ => true,
                        };
                        if sizes_compatible && resolution_compatible(&streams[a], &streams[b]) {
                            union(&mut parent, &mut component_hash, a, b, false);
                        }
                    }
                }
            }
            _ => {
                // Compare every potentially-equivalent pair in the
                // bucket, not just arrival-order neighbours (CB-2).
                // Sorting by size bounds the work — once a larger
                // member is outside tolerance, every later one is
                // too. Zero size is the unknown sentinel, not a
                // known equal size (SEL-4).
                let mut sized: Vec<(u64, usize)> = members
                    .iter()
                    .filter_map(|&index| {
                        streams[index]
                            .video_size
                            .filter(|size| *size > 0)
                            .map(|size| (size, index))
                    })
                    .collect();
                sized.sort_unstable();
                for (position, &(size_a, a)) in sized.iter().enumerate() {
                    for &(size_b, b) in &sized[position + 1..] {
                        if !sizes_equivalent(size_a, size_b) {
                            break;
                        }
                        if resolution_compatible(&streams[a], &streams[b]) {
                            union(&mut parent, &mut component_hash, a, b, false);
                        }
                    }
                }
            }
        }
    }

    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    for index in 0..streams.len() {
        let root = find(&mut parent, index);
        groups.entry(root).or_default().push(index);
    }
    let mut result: Vec<StreamGroup> = groups
        .into_values()
        .map(|mut members| {
            members.sort_by_key(|index| rank_position[index]);
            let representative = members[0];
            let alternates = members[1..].to_vec();
            let tier = if members.len() == 1 {
                DedupTier::Single
            } else if members.iter().any(|index| exact_pair[*index]) {
                DedupTier::ExactUrl
            } else {
                DedupTier::FileEquivalent
            };
            let mut addon_ids: Vec<String> = Vec::new();
            for index in &members {
                addon_ids.push(streams[*index].addon_id.clone());
                addon_ids.extend(streams[*index].also_from.iter().cloned());
            }
            addon_ids.sort();
            addon_ids.dedup();
            StreamGroup {
                representative,
                alternates,
                tier,
                addon_ids,
            }
        })
        .collect();
    result.sort_by_key(|group| rank_position[&group.representative]);
    result
}

// ---- Bounded fallback (AGG-06) --------------------------------------------

/// Maximum total playback attempts (initial try + fallbacks)
/// before giving up and reporting failure. Never unlimited.
pub const MAX_FALLBACK_ATTEMPTS: usize = 3;
/// Wall-clock budget for one fallback sequence, measured from
/// its first failure (SEL-1) — not from playback start, so
/// successful playback before a mid-title failure and time
/// spent awaiting hand-picked confirmation consume none of it.
/// The same bound caps a single stuck-loading attempt. See
/// [`FallbackBudget`], the executor-side tracker.
pub const FALLBACK_BUDGET: Duration = Duration::from_secs(60);

/// Bounded fallback execution budget (SEL-1): total attempts
/// (initial + fallbacks) capped at [`MAX_FALLBACK_ATTEMPTS`],
/// sequence time capped at [`FALLBACK_BUDGET`] from the first
/// failure, confirmation waits paused, stuck loading bounded.
///
/// The executor drives it with monotonic `now_secs` (the same
/// clock the orchestrator ticks on): [`record_attempt`] before
/// loading each attempt (a `false` return means do not load),
/// [`record_playing`] on engine-confirmed playback,
/// [`record_failure`] on error, [`pause`]/[`resume`] around a
/// confirmation prompt, and [`can_advance`]/[`is_exceeded`] on
/// every tick so a hung attempt terminates instead of waiting
/// forever. Engine-confirmed playback ends the sequence: a
/// later failure starts a fresh clock, while the attempt cap
/// stays total across the title. Non-finite timestamps fail
/// closed (latched exceeded) rather than leaving the sequence
/// unbounded.
///
/// [`record_attempt`]: FallbackBudget::record_attempt
/// [`record_playing`]: FallbackBudget::record_playing
/// [`record_failure`]: FallbackBudget::record_failure
/// [`pause`]: FallbackBudget::pause
/// [`resume`]: FallbackBudget::resume
/// [`can_advance`]: FallbackBudget::can_advance
/// [`is_exceeded`]: FallbackBudget::is_exceeded
#[derive(Debug, Clone, PartialEq)]
pub struct FallbackBudget {
    max_attempts: usize,
    attempts_used: usize,
    /// When the current attempt started loading; cleared on
    /// playing/failure. Bounds stuck `Loading`/`Buffering`.
    attempt_started_at: Option<f64>,
    /// First failure of the current sequence; the budget clock.
    sequence_started_at: Option<f64>,
    paused_at: Option<f64>,
    paused_total_secs: f64,
    latched_exceeded: bool,
}

impl FallbackBudget {
    /// Budget for at most `max_attempts` total attempts, itself
    /// capped at [`MAX_FALLBACK_ATTEMPTS`] whatever the caller
    /// (or a hand-extended plan) asks for.
    pub fn new(max_attempts: usize) -> Self {
        Self {
            max_attempts: max_attempts.min(MAX_FALLBACK_ATTEMPTS),
            attempts_used: 0,
            attempt_started_at: None,
            sequence_started_at: None,
            paused_at: None,
            paused_total_secs: 0.0,
            latched_exceeded: false,
        }
    }

    pub fn max_attempts(&self) -> usize {
        self.max_attempts
    }

    pub fn attempts_used(&self) -> usize {
        self.attempts_used
    }

    /// Register an attempt about to load. Returns `false` —
    /// do not load — when the total attempt cap is reached,
    /// the budget is already exceeded at `now_secs`, or the
    /// timestamp is non-finite.
    pub fn record_attempt(&mut self, now_secs: f64) -> bool {
        if !now_secs.is_finite() {
            self.latched_exceeded = true;
            return false;
        }
        if self.attempts_used >= self.max_attempts || self.is_exceeded(now_secs) {
            return false;
        }
        self.attempts_used += 1;
        self.attempt_started_at = Some(now_secs);
        true
    }

    /// Engine-confirmed playback: the loading bound clears and
    /// the failure sequence ends, so a later mid-title failure
    /// starts a fresh budget clock instead of inheriting one
    /// from before hours of successful playback.
    pub fn record_playing(&mut self) {
        self.attempt_started_at = None;
        self.sequence_started_at = None;
        self.paused_at = None;
        self.paused_total_secs = 0.0;
    }

    /// An attempt failed. The first failure of a sequence
    /// stamps the budget clock; later failures do not re-stamp
    /// it, so retrying cannot extend the sequence.
    pub fn record_failure(&mut self, now_secs: f64) {
        self.attempt_started_at = None;
        if !now_secs.is_finite() {
            self.latched_exceeded = true;
            return;
        }
        if self.sequence_started_at.is_none() {
            self.sequence_started_at = Some(now_secs);
        }
    }

    /// Pause the sequence clock while awaiting hand-picked
    /// confirmation: user think-time is not fallback time.
    /// No-op before the first failure or while already paused.
    pub fn pause(&mut self, now_secs: f64) {
        if !now_secs.is_finite() {
            self.latched_exceeded = true;
            return;
        }
        if self.sequence_started_at.is_some() && self.paused_at.is_none() {
            self.paused_at = Some(now_secs);
        }
    }

    /// Resume after confirmation; the paused span is excluded
    /// from [`elapsed`](Self::elapsed).
    pub fn resume(&mut self, now_secs: f64) {
        if !now_secs.is_finite() {
            self.latched_exceeded = true;
            return;
        }
        if let Some(paused_at) = self.paused_at.take() {
            self.paused_total_secs += (now_secs - paused_at).max(0.0);
        }
    }

    /// Sequence time consumed so far, excluding paused spans;
    /// `None` before the first failure (successful playback and
    /// initial loading are not sequence time). Frozen while
    /// paused.
    pub fn elapsed(&self, now_secs: f64) -> Option<Duration> {
        let started = self.sequence_started_at?;
        let end = self.paused_at.unwrap_or(now_secs);
        if !end.is_finite() {
            return Some(Duration::MAX);
        }
        let secs = (end - started - self.paused_total_secs).max(0.0);
        Some(Duration::try_from_secs_f64(secs).unwrap_or(Duration::MAX))
    }

    /// Whether the budget is spent at `now_secs`: sequence time
    /// past [`FALLBACK_BUDGET`], a single attempt loading past
    /// it, a latched non-finite timestamp, or a non-finite
    /// `now_secs` itself (fail closed).
    pub fn is_exceeded(&self, now_secs: f64) -> bool {
        if self.latched_exceeded || !now_secs.is_finite() {
            return true;
        }
        if self
            .elapsed(now_secs)
            .is_some_and(|elapsed| elapsed > FALLBACK_BUDGET)
        {
            return true;
        }
        self.attempt_started_at
            .is_some_and(|started| now_secs - started > FALLBACK_BUDGET.as_secs_f64())
    }

    /// Whether another attempt may load at `now_secs`: total
    /// attempts remain and the time budget is not spent.
    pub fn can_advance(&self, now_secs: f64) -> bool {
        self.attempts_used < self.max_attempts && !self.is_exceeded(now_secs)
    }
}

/// Whether the initial stream was chosen by the recommender or
/// by the user. Only auto-selected streams may fall back
/// silently; a hand-picked stream asks first (AGG-06).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionOrigin {
    Auto,
    HandPicked,
}

/// Playback state a fallback attempt must preserve.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackPreservation {
    pub position_secs: f64,
    pub audio_language: Option<String>,
    pub subtitle_language: Option<String>,
    pub subtitles_off: bool,
}

impl PlaybackPreservation {
    /// Where the next attempt resumes: rewound 3 s once past 5 s
    /// (so the viewer re-hears the cut point), never negative.
    pub fn resume_position_secs(&self) -> f64 {
        if self.position_secs > 5.0 {
            (self.position_secs - 3.0).max(0.0)
        } else {
            self.position_secs.max(0.0)
        }
    }
}

/// One attributed attempt in a fallback plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackAttempt {
    pub stream_index: usize,
    pub addon_id: String,
    pub addon_name: String,
    pub host: Option<String>,
    /// Plain attribution for the non-modal notice, e.g.
    /// `via Fixture B (cdn.example.org)`. Host only, never a URL.
    pub attribution: String,
}

/// A bounded, attributed fallback plan. Executing it (egress
/// re-validation per attempt, position/track restore, no
/// watched-marking on total failure) is the player's job; this
/// is the policy it executes.
#[derive(Debug, Clone, PartialEq)]
pub struct FallbackPlan {
    pub attempts: Vec<FallbackAttempt>,
    /// True when the initial stream was hand-picked and a switch
    /// would occur: ask the user before advancing.
    pub requires_confirmation: bool,
    pub preservation: PlaybackPreservation,
}

impl FallbackPlan {
    /// The attempt to try after `failed_attempts` failures, or
    /// `None` when the bounded plan is exhausted. Never yields
    /// past [`MAX_FALLBACK_ATTEMPTS`] total attempts, even if
    /// the public `attempts` vec was hand-extended.
    pub fn next_after(&self, failed_attempts: usize) -> Option<&FallbackAttempt> {
        if failed_attempts >= MAX_FALLBACK_ATTEMPTS {
            return None;
        }
        self.attempts.get(failed_attempts)
    }

    /// Execution budget for this plan: total attempts bounded
    /// by the plan length and [`MAX_FALLBACK_ATTEMPTS`], time
    /// by [`FALLBACK_BUDGET`] from the first failure (SEL-1).
    pub fn budget(&self) -> FallbackBudget {
        FallbackBudget::new(self.attempts.len())
    }
}

fn attempt_for(index: usize, stream: &ResolvedStream) -> FallbackAttempt {
    FallbackAttempt {
        stream_index: index,
        addon_id: stream.addon_id.clone(),
        addon_name: stream.addon_name.clone(),
        host: stream.host().map(str::to_owned),
        attribution: match stream.host() {
            Some(host) => format!("via {} ({host})", stream.addon_name),
            None => format!("via {}", stream.addon_name),
        },
    }
}

/// Plan fallback from `initial_index`: the initial attempt plus
/// up to [`MAX_FALLBACK_ATTEMPTS`] − 1 alternates, preferring a
/// different addon *and* host, then a different host, then a
/// different addon, in rank order within each diversity tier.
/// Hard-excluded streams and exact-identity repeats of an
/// attempted stream are never planned (the same URL with the
/// same request headers will not recover; the same URL with
/// different headers is a distinct variant and may be planned,
/// SEL-3).
pub fn plan_fallback(
    streams: &[ResolvedStream],
    initial_index: usize,
    origin: SelectionOrigin,
    preferences: &StreamPreferences,
    preservation: PlaybackPreservation,
) -> FallbackPlan {
    let mut attempts: Vec<FallbackAttempt> = Vec::new();
    if let Some(initial) = streams.get(initial_index) {
        attempts.push(attempt_for(initial_index, initial));
        let ranked = rank_streams(streams, preferences);
        let candidates: Vec<usize> = ranked
            .iter()
            .filter(|scored| scored.excluded.is_none() && scored.index != initial_index)
            .map(|scored| scored.index)
            .collect();
        // Diversity tiers, best first.
        for tier in 0..4 {
            for &index in &candidates {
                if attempts.len() >= MAX_FALLBACK_ATTEMPTS {
                    break;
                }
                if attempts.iter().any(|attempt| attempt.stream_index == index) {
                    continue;
                }
                let candidate = &streams[index];
                let candidate_identity = stream_identity(candidate);
                if attempts.iter().any(|attempt| {
                    stream_identity(&streams[attempt.stream_index]) == candidate_identity
                }) {
                    continue;
                }
                let diverse = attempts.iter().all(|attempt| {
                    let tried = &streams[attempt.stream_index];
                    let different_addon = tried.addon_id != candidate.addon_id;
                    let different_host = tried.host() != candidate.host();
                    match tier {
                        0 => different_addon && different_host,
                        1 => different_host,
                        2 => different_addon,
                        _ => true,
                    }
                });
                if diverse {
                    attempts.push(attempt_for(index, candidate));
                }
            }
        }
    }
    FallbackPlan {
        requires_confirmation: origin == SelectionOrigin::HandPicked && attempts.len() > 1,
        attempts,
        preservation,
    }
}

// ---- Incremental merge (AGG-05) -------------------------------------------

/// Where a merged entry came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamOrigin {
    /// Index into the frozen (already painted) list.
    Frozen(usize),
    /// Index into the late-arriving list.
    Late(usize),
}

/// Result of appending late results under a frozen list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedStreams {
    /// Frozen entries in their original order, then late entries
    /// ranked among themselves. The frozen prefix never reorders,
    /// so focus, scroll anchor, and the recommended pick hold.
    pub entries: Vec<StreamOrigin>,
    /// Late entries dropped as exact-identity duplicates (URL +
    /// request proxy headers, SEL-3) of frozen or earlier late
    /// entries.
    pub duplicates_dropped: usize,
}

pub fn merge_late_streams(
    frozen: &[ResolvedStream],
    late: &[ResolvedStream],
    preferences: &StreamPreferences,
) -> MergedStreams {
    // Hash set, not a linear scan: O(frozen + late) instead of
    // O(frozen × late) duplicate checks (F-SEL1). Membership only;
    // entry order still comes from the ranked late list.
    let mut seen: HashSet<(&str, Option<String>)> = frozen.iter().map(stream_identity).collect();
    let mut entries: Vec<StreamOrigin> = (0..frozen.len()).map(StreamOrigin::Frozen).collect();
    let mut duplicates_dropped = 0;
    for scored in rank_streams(late, preferences) {
        if !seen.insert(stream_identity(&late[scored.index])) {
            duplicates_dropped += 1;
            continue;
        }
        entries.push(StreamOrigin::Late(scored.index));
    }
    MergedStreams {
        entries,
        duplicates_dropped,
    }
}

// ---- Subtitle ranking (SUB-04 / AUD-01) -----------------------------------

/// Track flavour parsed from the subtitle label/id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleKind {
    Normal,
    Forced,
    /// SDH / hearing-impaired / CC.
    Sdh,
    Commentary,
}

impl SubtitleKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Normal => "subtitles",
            Self::Forced => "forced subtitles",
            Self::Sdh => "SDH subtitles",
            Self::Commentary => "commentary subtitles",
        }
    }
}

/// Separate subtitle-language preference (AUD-01).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SubtitlePreferences {
    pub preferred_languages: Vec<String>,
    pub prefer_sdh: bool,
    /// Commentary tracks are never auto-selected unless allowed.
    pub allow_commentary: bool,
}

/// One subtitle scored under a preference set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScoredSubtitle {
    pub index: usize,
    pub score: i32,
    /// Canonical language code, variant-preserving
    /// (`spa-419`, `zho-hant`; plain `eng` when no variant).
    pub language: String,
    pub kind: SubtitleKind,
    pub reasons: Vec<SelectionReason>,
    /// Index of the earlier subtitle this duplicates (same
    /// language + URL, or same language + kind + label). Marked,
    /// not discarded (AGG-02).
    pub duplicate_of: Option<usize>,
}

fn subtitle_kind(subtitle: &ResolvedSubtitle) -> SubtitleKind {
    // Bounded per field (SEL-12), like every other label scan:
    // cloning/uppercasing/tokenizing a salvage-sized label (and
    // linearly probing its token list) is attacker-priced work
    // on the ranking path. Kind markers sit at the front of real
    // labels; a marker beyond the cap stays honestly unknown
    // (normal), and `bounded_label` drops a straddling token
    // whole so a truncated marker never half-matches.
    // Team 13b: live OpenSubtitles-v3 entries have no label, so
    // kind markers live in `subtitleFileName` (`.SDH.`,
    // `.forced.`) and sometimes `movieReleaseName`. Scan all
    // four, each bounded like the label.
    let text = format!(
        "{} {} {} {}",
        bounded_label(subtitle.label.as_deref()),
        bounded_label(subtitle.subtitle_file_name.as_deref()),
        bounded_label(subtitle.release_name.as_deref()),
        bounded_label(Some(&subtitle.id))
    )
    .to_ascii_uppercase();
    let tokens: Vec<&str> = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    let has = |token: &str| tokens.contains(&token);
    if has("COMMENTARY") {
        SubtitleKind::Commentary
    } else if has("FORCED") {
        SubtitleKind::Forced
    } else if has("SDH") || has("HI") || has("CC") || has("HOH") || text.contains("HEARING") {
        SubtitleKind::Sdh
    } else {
        SubtitleKind::Normal
    }
}

type DuplicateLabelKey = (String, Option<usize>);

/// Bounded duplicate-identity key for a subtitle label
/// (SEL-12): the historical normalization (whitespace collapsed,
/// ASCII-lowercased) applied only to the first
/// [`MAX_LABEL_SCAN_BYTES`] bytes — the same cap label scanning
/// and tie keys use — plus the full length when the label was
/// truncated, mirroring [`BoundedLabel`]. Labels are
/// addon-controlled and may be salvage-sized (256 KB), so the
/// full normalized label is never cloned or hashed. An
/// untruncated label keeps the exact historical identity
/// (case/whitespace variants duplicate despite different raw
/// lengths); a truncated one is identified by its normalized
/// prefix and length, so bytes beyond the cap no longer decide
/// identity. A label whose capped prefix normalizes to nothing
/// (whitespace-only, or its first token sits wholly beyond the
/// cap) has no label identity, as whitespace-only labels never
/// did.
fn duplicate_label_key(label: &str) -> Option<DuplicateLabelKey> {
    let mut cut = label.len().min(MAX_LABEL_SCAN_BYTES);
    while !label.is_char_boundary(cut) {
        cut -= 1;
    }
    let normalized = label[..cut]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if normalized.is_empty() {
        return None;
    }
    Some((
        normalized,
        (label.len() > MAX_LABEL_SCAN_BYTES).then_some(label.len()),
    ))
}

/// Canonical primary + preserved variant subtags (`es-419` →
/// (`spa`, `419`), `zh-Hant` → (`zho`, `hant`), `eng` →
/// (`eng`, none)). Team 13b: external ranking used to collapse
/// variants entirely, so a Latin-American Spanish preference
/// scored a Castilian track identically. Variant subtags are
/// bounded to short alphanumeric tokens; anything else is
/// dropped rather than carried into scoring/identity.
fn language_variant(code: &str) -> (String, Option<String>) {
    let normalized = code.trim().to_ascii_lowercase().replace('_', "-");
    let mut parts = normalized.split('-');
    let primary = canonical_language(parts.next().unwrap_or_default());
    let variant: Vec<&str> = parts
        .filter(|part| {
            !part.is_empty() && part.len() <= 8 && part.chars().all(|c| c.is_ascii_alphanumeric())
        })
        .take(3)
        .collect();
    let variant = (!variant.is_empty()).then(|| variant.join("-"));
    (primary, variant)
}

/// Variant-preserving display/identity form: `spa-419`, `eng`.
fn variant_language(code: &str) -> String {
    match language_variant(code) {
        (primary, Some(variant)) => format!("{primary}-{variant}"),
        (primary, None) => primary,
    }
}

/// Rank subtitles: preferred language first (canonical codes, so
/// `en` matches `eng`; variant subtags preserved — an exact
/// variant match beats a generic track, which beats a different
/// variant of the same language), then kind (normal/forced
/// ahead of SDH unless preferred; commentary last unless
/// allowed), duplicates sunk but retained. Deterministic under
/// input permutation.
pub fn rank_subtitles(
    subtitles: &[ResolvedSubtitle],
    preferences: &SubtitlePreferences,
) -> Vec<ScoredSubtitle> {
    let mut scored: Vec<ScoredSubtitle> = subtitles
        .iter()
        .enumerate()
        .map(|(index, subtitle)| {
            let (primary, variant) = language_variant(&subtitle.lang);
            let language = variant_language(&subtitle.lang);
            let kind = subtitle_kind(subtitle);
            let mut reasons: Vec<SelectionReason> = Vec::new();
            let mut add = |points: i32, text: String| {
                if points != 0 {
                    reasons.push(SelectionReason { points, text });
                }
            };
            // Variant-preserving preference match (Team 13b):
            // exact variant > generic preference/track > unknown
            // variant > different variant of the same language.
            // Adjustments stay under the 100-point position step,
            // so preference order still dominates variant fit.
            // `und` never earns the bonus (as in
            // `preference_position`).
            let mut best: Option<i32> = None;
            if primary != "und" {
                for (position, preference) in preferences.preferred_languages.iter().enumerate() {
                    let (pref_primary, pref_variant) = language_variant(preference);
                    if pref_primary != primary {
                        continue;
                    }
                    let adjustment = match (&pref_variant, &variant) {
                        (Some(pref), Some(track)) if pref == track => 40,
                        (Some(_), Some(_)) => -40,
                        (Some(_), None) => -10,
                        (None, _) => 0,
                    };
                    let points = preference_bonus(1000, 100, position) + adjustment;
                    best = Some(best.map_or(points, |current: i32| current.max(points)));
                }
            }
            if let Some(points) = best {
                add(
                    points,
                    format!("{} {}", language_name(&primary), kind.label()),
                );
            }
            match kind {
                SubtitleKind::Normal => add(30, "full subtitles".into()),
                SubtitleKind::Forced => add(10, "forced only".into()),
                SubtitleKind::Sdh => {
                    if preferences.prefer_sdh {
                        add(40, "SDH — preferred".into());
                    } else {
                        add(-20, "SDH".into());
                    }
                }
                SubtitleKind::Commentary => {
                    if !preferences.allow_commentary {
                        add(-500, "commentary — not auto-selected".into());
                    }
                }
            }
            if subtitle
                .label
                .as_deref()
                .is_some_and(|l| !l.trim().is_empty())
            {
                add(5, "labelled".into());
            } else if subtitle
                .subtitle_file_name
                .as_deref()
                .is_some_and(|l| !l.trim().is_empty())
                || subtitle
                    .release_name
                    .as_deref()
                    .is_some_and(|l| !l.trim().is_empty())
            {
                // No label (the live OpenSubtitles-v3 shape), but
                // the release/file name identifies the track.
                add(5, "release identified".into());
            }
            let corroboration = distinct_others(&subtitle.addon_id, &subtitle.also_from);
            if corroboration > 0 {
                add(
                    (5 * corroboration as i32).min(15),
                    "also offered elsewhere".into(),
                );
            }
            reasons.sort_by_key(|reason| std::cmp::Reverse(reason.points.abs()));
            ScoredSubtitle {
                index,
                score: reasons.iter().map(|reason| reason.points).sum(),
                language,
                kind,
                reasons,
                duplicate_of: None,
            }
        })
        .collect();

    // Mark duplicates against the best-ranked earlier entry with
    // the same identity; sink them below non-duplicates.
    // Tie keys (bounded borrows + SHA-256) are precomputed once and shared
    // by both sorts, and identities are hash-indexed instead of
    // linearly scanned (F-SEL1).
    let tie_keys: Vec<_> = subtitles.iter().map(subtitle_tie_key).collect();
    let mut order: Vec<usize> = (0..scored.len()).collect();
    order.sort_by(|&a, &b| {
        scored[b]
            .score
            .cmp(&scored[a].score)
            .then(tie_keys[scored[a].index].cmp(&tie_keys[scored[b].index]))
    });
    // `SubtitleKind` has no `Hash`; encode it as a discriminant.
    fn kind_key(kind: SubtitleKind) -> u8 {
        match kind {
            SubtitleKind::Normal => 0,
            SubtitleKind::Forced => 1,
            SubtitleKind::Sdh => 2,
            SubtitleKind::Commentary => 3,
        }
    }
    // Duplicate identity (CB-3) is two separate indexes, as
    // documented on `ScoredSubtitle::duplicate_of`: same language
    // + URL, OR same language + kind + label. A shared URL
    // duplicates even when labels differ (`English` vs
    // `English (US)`), and a shared label duplicates even across
    // URLs. Only canonical (non-duplicate) entries register their
    // identities, so `duplicate_of` always names a retained entry;
    // when both indexes match different canonicals, the
    // best-ranked one is named. Values are (subtitle index, rank).
    // Duplicate identity keeps the region subtag (SEL-8):
    // `en-US` and `en-GB` are distinct tracks a user may want,
    // while `en`/`eng` (no region) still duplicate each other.
    fn duplicate_language_key(lang: &str) -> String {
        let normalized = lang.trim().to_ascii_lowercase().replace('_', "-");
        let mut parts = normalized.split('-');
        let primary = canonical_language(parts.next().unwrap_or_default());
        match parts.next().filter(|region| !region.is_empty()) {
            Some(region) => format!("{primary}-{region}"),
            None => primary,
        }
    }
    let mut by_url: HashMap<(String, String), (usize, usize)> = HashMap::new();
    // Label identity is the bounded `duplicate_label_key`
    // (SEL-12), never a clone of the full normalized label.
    let mut by_label: HashMap<(String, u8, DuplicateLabelKey), (usize, usize)> = HashMap::new();
    for (rank, position) in order.into_iter().enumerate() {
        let subtitle = &subtitles[scored[position].index];
        let duplicate_language = duplicate_language_key(&subtitle.lang);
        let url_key = (duplicate_language.clone(), subtitle.url.as_str().to_owned());
        let label_key = subtitle
            .label
            .as_deref()
            .and_then(duplicate_label_key)
            .map(|label| (duplicate_language, kind_key(scored[position].kind), label));
        let duplicate_of = [
            by_url.get(&url_key).copied(),
            label_key
                .as_ref()
                .and_then(|key| by_label.get(key).copied()),
        ]
        .into_iter()
        .flatten()
        .min_by_key(|&(_, canonical_rank)| canonical_rank)
        .map(|(canonical, _)| canonical);
        match duplicate_of {
            Some(canonical) => {
                scored[position].duplicate_of = Some(canonical);
                // Penalty on-ledger (SEL-8): score always equals
                // the sum of its reasons.
                scored[position].score -= 1000;
                scored[position].reasons.push(SelectionReason {
                    points: -1000,
                    text: "duplicate of an earlier track".into(),
                });
                scored[position]
                    .reasons
                    .sort_by_key(|reason| std::cmp::Reverse(reason.points.abs()));
            }
            None => {
                by_url.insert(url_key, (scored[position].index, rank));
                if let Some(label_key) = label_key {
                    by_label.insert(label_key, (scored[position].index, rank));
                }
            }
        }
    }

    // Duplicates sink below *every* non-duplicate (CB-3): the
    // score penalty alone could leave a preferred-language
    // duplicate tied with or above a lower-scored non-duplicate.
    scored.sort_by(|a, b| {
        a.duplicate_of
            .is_some()
            .cmp(&b.duplicate_of.is_some())
            .then(b.score.cmp(&a.score))
            .then(tie_keys[a.index].cmp(&tie_keys[b.index]))
    });
    scored
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streams::Seekability;
    use url::Url;

    fn stream(addon: &str, host: &str, name: &str) -> ResolvedStream {
        let hints = parse_hints(Some(name), None);
        ResolvedStream {
            addon_id: addon.into(),
            addon_name: format!("Fixture {addon}"),
            also_from: Vec::new(),
            name: Some(name.into()),
            title: None,
            description: None,
            url: Url::parse(&format!(
                "https://{host}/{}.mkv",
                name.to_ascii_lowercase().replace([' ', '/'], "-")
            ))
            .unwrap(),
            resolution: hints.resolution,
            badges: hints.badges,
            seekability: Seekability::Unknown,
            binge_group: None,
            filename: None,
            video_hash: None,
            video_size: None,
            not_web_ready: false,
            proxy_headers: None,
            embedded_subtitles: Vec::new(),
            rejected_embedded_subtitles: 0,
        }
    }

    fn subtitle(addon: &str, id: &str, lang: &str, label: Option<&str>) -> ResolvedSubtitle {
        ResolvedSubtitle {
            addon_id: addon.into(),
            addon_name: format!("Fixture {addon}"),
            also_from: Vec::new(),
            id: id.into(),
            lang: lang.into(),
            label: label.map(str::to_owned),
            encoding: None,
            fps_milli: None,
            release_name: None,
            subtitle_file_name: None,
            url: Url::parse(&format!("https://subs.example.org/{addon}-{id}.srt")).unwrap(),
        }
    }

    #[test]
    fn unknown_attributes_stay_unknown_with_provenance() {
        let plain = stream("a", "cdn.example.org", "Fixture mystery");
        let attributes = stream_attributes(&plain);
        assert_eq!(attributes.resolution.value, None);
        assert_eq!(attributes.resolution.provenance, Provenance::Unknown);
        assert_eq!(attributes.size_bytes.provenance, Provenance::Unknown);
        assert_eq!(attributes.audio_languages_provenance, Provenance::Unknown);

        let mut sized = stream("a", "cdn.example.org", "Fixture 1080p WEB-DL 1.4 GB");
        let parsed = stream_attributes(&sized);
        assert_eq!(parsed.resolution.value, Some(1080));
        assert_eq!(parsed.resolution.provenance, Provenance::ParsedLabel);
        assert_eq!(parsed.size_bytes.provenance, Provenance::ParsedLabel);
        sized.video_size = Some(1_400_000_000);
        let structured = stream_attributes(&sized);
        assert_eq!(structured.size_bytes.value, Some(1_400_000_000));
        assert_eq!(structured.size_bytes.provenance, Provenance::Structured);
    }

    #[test]
    fn hdr_badge_strength_wins_regardless_of_badge_order() {
        // CB-7: "DV wins over plain HDR" must not depend on the
        // order a badge producer emitted them in.
        use crate::streams::StreamBadge;
        let cases: [(&[StreamBadge], HdrKind); 6] = [
            (
                &[StreamBadge::DolbyVision, StreamBadge::Hdr],
                HdrKind::DolbyVision,
            ),
            (
                &[StreamBadge::Hdr, StreamBadge::DolbyVision],
                HdrKind::DolbyVision,
            ),
            (
                &[StreamBadge::DolbyVision, StreamBadge::Hdr10Plus],
                HdrKind::DolbyVision,
            ),
            (
                &[StreamBadge::Hdr10Plus, StreamBadge::Hdr],
                HdrKind::Hdr10Plus,
            ),
            (
                &[StreamBadge::Hdr, StreamBadge::Hdr10Plus],
                HdrKind::Hdr10Plus,
            ),
            (&[StreamBadge::Hdr], HdrKind::Hdr),
        ];
        for (badges, expected) in cases {
            let mut s = stream("a", "cdn.example.org", "Fixture 2160p WEB-DL");
            s.badges = badges.to_vec();
            assert_eq!(
                stream_attributes(&s).hdr.value,
                Some(expected),
                "{badges:?}"
            );
        }
    }

    #[test]
    fn quality_cap_and_codec_exclude_only_known_attributes() {
        let streams = vec![
            stream("a", "cdn.example.org", "Fixture 2160p WEB-DL AV1"),
            stream("b", "cdn.example.org", "Fixture 1080p WEB-DL HEVC"),
            stream("c", "cdn.example.org", "Fixture mystery"),
        ];
        let preferences = StreamPreferences {
            max_resolution: Some(1080),
            supported_video_codecs: vec!["HEVC".into(), "H.264".into()],
            ..StreamPreferences::new()
        };
        let ranked = rank_streams(&streams, &preferences);
        // 2160p over cap (excluded), mystery unknown codec/resolution
        // stays eligible below the known-good 1080p HEVC.
        assert_eq!(ranked[0].index, 1);
        assert_eq!(ranked[1].index, 2);
        assert_eq!(ranked[1].excluded, None);
        assert!(matches!(
            ranked[2].excluded,
            Some(ExcludedReason::OverQualityCap { .. })
        ));
        let pick = recommend(&streams, &preferences).unwrap();
        assert_eq!(pick.index, 1);
        assert!(pick.why.contains("1080p"), "{}", pick.why);
        assert!(pick.why.contains("HEVC"), "{}", pick.why);

        // Codec-only exclusion names the codec.
        let codec_only = StreamPreferences {
            supported_video_codecs: vec!["H.264".into()],
            ..StreamPreferences::new()
        };
        let ranked = rank_streams(&streams, &codec_only);
        let av1 = ranked.iter().find(|s| s.index == 0).unwrap();
        assert_eq!(
            av1.excluded,
            Some(ExcludedReason::UnsupportedCodec {
                codec: "AV1".into()
            })
        );
        // Everything excluded → no pick, reasons still inspectable.
        let impossible = StreamPreferences {
            max_resolution: Some(240),
            ..StreamPreferences::new()
        };
        assert!(recommend(&streams[..2], &impossible).is_none());
    }

    #[test]
    fn separate_audio_and_subtitle_language_preferences() {
        let mut with_subs = stream("a", "cdn.example.org", "Fixture 1080p WEB-DL");
        with_subs.embedded_subtitles = vec![subtitle("a", "1", "ara", Some("Arabic"))];
        let streams = vec![
            stream("b", "cdn.example.org", "Fixture 2160p WEB-DL ENG"),
            with_subs,
        ];
        // Arabic subtitles preferred: 1080p+subs beats bare 2160p.
        let sub_pref = StreamPreferences {
            preferred_subtitle_languages: vec!["ar".into()],
            ..StreamPreferences::new()
        };
        let pick = recommend(&streams, &sub_pref).unwrap();
        assert_eq!(pick.index, 1);
        assert!(pick.why.contains("Arabic subtitles"), "{}", pick.why);
        // English audio preferred instead: the 2160p ENG wins.
        let audio_pref = StreamPreferences {
            preferred_audio_languages: vec!["English".into()],
            ..StreamPreferences::new()
        };
        let pick = recommend(&streams, &audio_pref).unwrap();
        assert_eq!(pick.index, 0);
        assert!(pick.why.contains("English audio"), "{}", pick.why);
        // Canonicalization: en ≡ eng ≡ English.
        assert_eq!(canonical_language("en-US"), "eng");
        assert_eq!(canonical_language("ARA"), "ara");
        assert_eq!(canonical_language(""), "und");
    }

    // I-5: metadata must mirror lighthouse-core's
    // `canonical_language_tag` table exactly (57 primaries, 73
    // ISO 639-2 aliases incl. bibliographic variants), or stream
    // ranking silently misses languages core/player recognize.
    // Metadata's canonical form is the 639-2/T code (`fas`), so
    // the 639-1 primary and every 639-2 alias map onto it.
    #[test]
    fn canonical_language_mirrors_core_table() {
        let table: &[(&str, &[&str])] = &[
            ("eng", &["en", "eng"]),
            ("ara", &["ar", "ara"]),
            ("spa", &["es", "spa"]),
            ("fra", &["fr", "fra", "fre"]),
            ("deu", &["de", "deu", "ger"]),
            ("ita", &["it", "ita"]),
            ("por", &["pt", "por"]),
            ("rus", &["ru", "rus"]),
            ("jpn", &["ja", "jpn"]),
            ("kor", &["ko", "kor"]),
            ("zho", &["zh", "zho", "chi"]),
            ("hin", &["hi", "hin"]),
            ("tur", &["tr", "tur"]),
            ("nld", &["nl", "nld", "dut"]),
            ("pol", &["pl", "pol"]),
            ("swe", &["sv", "swe"]),
            ("dan", &["da", "dan"]),
            ("nor", &["no", "nor"]),
            ("fin", &["fi", "fin"]),
            ("fas", &["fa", "fas", "per"]),
            ("urd", &["ur", "urd"]),
            ("ben", &["bn", "ben"]),
            ("tam", &["ta", "tam"]),
            ("tel", &["te", "tel"]),
            ("mar", &["mr", "mar"]),
            ("ukr", &["uk", "ukr"]),
            ("ces", &["cs", "ces", "cze"]),
            ("ell", &["el", "ell", "gre"]),
            ("heb", &["he", "heb"]),
            ("ind", &["id", "ind"]),
            ("msa", &["ms", "msa", "may"]),
            ("vie", &["vi", "vie"]),
            ("tha", &["th", "tha"]),
            ("aze", &["az", "aze"]),
            ("kat", &["ka", "kat", "geo"]),
            ("hye", &["hy", "hye", "arm"]),
            ("eus", &["eu", "eus", "baq"]),
            ("glg", &["gl", "glg"]),
            ("cat", &["ca", "cat"]),
            ("hrv", &["hr", "hrv"]),
            ("srp", &["sr", "srp"]),
            ("bul", &["bg", "bul"]),
            ("mkd", &["mk", "mkd", "mac"]),
            ("slk", &["sk", "slk", "slo"]),
            ("slv", &["sl", "slv"]),
            ("lit", &["lt", "lit"]),
            ("lav", &["lv", "lav"]),
            ("est", &["et", "est"]),
            ("hun", &["hu", "hun"]),
            ("ron", &["ro", "ron", "rum"]),
            ("isl", &["is", "isl", "ice"]),
            ("gle", &["ga", "gle"]),
            ("cym", &["cy", "cym", "wel"]),
            ("bel", &["be", "bel"]),
            ("pus", &["ps", "pus"]),
            ("snd", &["sd", "snd"]),
            ("kur", &["ku", "kur"]),
        ];
        assert_eq!(table.len(), 57);
        for (canonical, forms) in table {
            for form in *forms {
                assert_eq!(canonical_language(form), *canonical, "form {form}");
            }
            // Label audio tokens and display names cover the
            // same primaries, not a narrower subset.
            let label = format!("Fixture 1080p WEB-DL {}", canonical.to_ascii_uppercase());
            assert_eq!(
                stream_attributes(&stream("a", "cdn.example.org", &label)).audio_languages,
                [*canonical],
                "label token {canonical}"
            );
            assert_ne!(
                language_name(canonical),
                canonical.to_ascii_uppercase(),
                "name {canonical}"
            );
        }
        // The pairs that diverged across crates, with subtags.
        assert_eq!(canonical_language("fa"), canonical_language("fas"));
        assert_eq!(canonical_language("fas-IR"), "fas");
        assert_eq!(canonical_language("he"), canonical_language("heb"));
        assert_eq!(canonical_language("HEB_IL"), "heb");
        assert_eq!(canonical_language("uk"), canonical_language("ukr"));
        assert_eq!(canonical_language("ukr-UA"), "ukr");
        // Unknown codes still pass through; blank stays `und`.
        assert_eq!(canonical_language("xyz"), "xyz");
        assert_eq!(canonical_language(""), "und");
    }

    #[test]
    fn hdr_preference_and_camera_copy_policy() {
        let streams = vec![
            stream("a", "cdn.example.org", "Fixture 2160p WEB-DL DV"),
            stream("b", "cdn.example.org", "Fixture 2160p WEB-DL"),
        ];
        let prefer = StreamPreferences {
            hdr: HdrPreference::Prefer,
            ..StreamPreferences::new()
        };
        assert_eq!(recommend(&streams, &prefer).unwrap().index, 0);
        let avoid = StreamPreferences {
            hdr: HdrPreference::Avoid,
            ..StreamPreferences::new()
        };
        assert_eq!(recommend(&streams, &avoid).unwrap().index, 1);

        // Camera copy ranks below unknown quality, but a lone CAM
        // is still the pick — with the reason stated.
        let cam_only = vec![stream("a", "cdn.example.org", "Fixture 1080p CAM")];
        let pick = recommend(&cam_only, &StreamPreferences::new()).unwrap();
        assert_eq!(pick.index, 0);
        let mixed = vec![
            stream("a", "cdn.example.org", "Fixture 2160p CAM"),
            stream("b", "cdn.example.org", "Fixture mystery"),
        ];
        assert_eq!(
            recommend(&mixed, &StreamPreferences::new()).unwrap().index,
            1
        );
    }

    #[test]
    fn ranking_is_permutation_invariant() {
        let streams = vec![
            stream("b", "cdn2.example.org", "Fixture 1080p WEB-DL"),
            stream("a", "cdn1.example.org", "Fixture 1080p WEB-DL"),
            stream("c", "cdn3.example.org", "Fixture 720p WEB-DL"),
            stream("a", "cdn1.example.org", "Fixture 2160p CAM"),
        ];
        let preferences = StreamPreferences::new();
        let forward: Vec<String> = rank_streams(&streams, &preferences)
            .iter()
            .map(|s| streams[s.index].url.to_string())
            .collect();
        let mut reversed = streams.clone();
        reversed.reverse();
        let backward: Vec<String> = rank_streams(&reversed, &preferences)
            .iter()
            .map(|s| reversed[s.index].url.to_string())
            .collect();
        assert_eq!(forward, backward);
    }

    #[test]
    fn dedup_groups_keep_alternates_and_provenance() {
        let mut a = stream("a", "cdn1.example.org", "Fixture 1080p WEB-DL");
        a.filename = Some("Fixture.Movie.2026.1080p.WEB-DL.mkv".into());
        a.video_size = Some(2_000_000_000);
        let mut b = stream("b", "cdn2.example.org", "Fixture 1080p WEB-DL copy");
        b.filename = Some("Fixture Movie 2026 1080p WEB-DL.mkv".into());
        b.video_size = Some(2_010_000_000); // within tolerance
        b.also_from = vec!["c".into()];
        // Near-duplicate: same label, different encode size.
        let mut near = stream("d", "cdn3.example.org", "Fixture 1080p WEB-DL small");
        near.filename = Some("Fixture.Movie.2026.1080p.WEB-DL.mkv".into());
        near.video_size = Some(700_000_000);
        let streams = vec![a, b, near];
        let groups = group_streams(&streams, &StreamPreferences::new());
        assert_eq!(groups.len(), 2, "{groups:?}");
        let merged = groups.iter().find(|g| g.alternates.len() == 1).unwrap();
        assert_eq!(merged.tier, DedupTier::FileEquivalent);
        assert_eq!(merged.addon_ids, ["a", "b", "c"]);
        let single = groups.iter().find(|g| g.alternates.is_empty()).unwrap();
        assert_eq!(single.tier, DedupTier::Single);
        assert_eq!(single.representative, 2);

        // Exact URL groups as ExactUrl even without size/filename.
        let mut dup = streams[0].clone();
        dup.addon_id = "z".into();
        dup.filename = None;
        dup.video_size = None;
        let mut original = streams[0].clone();
        original.filename = None;
        original.video_size = None;
        let groups = group_streams(&[original, dup], &StreamPreferences::new());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].tier, DedupTier::ExactUrl);
        assert_eq!(groups[0].addon_ids, ["a", "z"]);
    }

    #[test]
    fn fallback_plan_is_bounded_diverse_and_attributed() {
        let streams = vec![
            stream("a", "cdn1.example.org", "Fixture 2160p WEB-DL"),
            stream("a", "cdn1.example.org", "Fixture 1080p WEB-DL"),
            stream("b", "cdn2.example.org", "Fixture 1080p BluRay"),
            stream("c", "cdn3.example.org", "Fixture 720p WEB-DL"),
            stream("d", "cdn4.example.org", "Fixture 720p HDTV"),
        ];
        let preservation = PlaybackPreservation {
            position_secs: 125.0,
            audio_language: Some("eng".into()),
            subtitle_language: Some("ara".into()),
            subtitles_off: false,
        };
        let plan = plan_fallback(
            &streams,
            0,
            SelectionOrigin::Auto,
            &StreamPreferences::new(),
            preservation.clone(),
        );
        assert_eq!(plan.attempts.len(), MAX_FALLBACK_ATTEMPTS);
        assert!(!plan.requires_confirmation);
        // Diversity: fallbacks come from other addons/hosts first.
        assert_ne!(plan.attempts[1].addon_id, "a");
        assert_ne!(plan.attempts[2].addon_id, "a");
        assert_ne!(plan.attempts[1].host, plan.attempts[2].host);
        assert!(plan.attempts[1].attribution.starts_with("via Fixture"));
        assert!(!plan.attempts[1].attribution.contains("http"));
        assert_eq!(
            plan.next_after(1).unwrap().stream_index,
            plan.attempts[1].stream_index
        );
        assert!(plan.next_after(MAX_FALLBACK_ATTEMPTS).is_none());
        // Preservation: −3 s past 5 s, languages carried.
        assert_eq!(plan.preservation.resume_position_secs(), 122.0);
        assert_eq!(plan.preservation.subtitle_language.as_deref(), Some("ara"));
        let early = PlaybackPreservation {
            position_secs: 4.0,
            ..preservation.clone()
        };
        assert_eq!(early.resume_position_secs(), 4.0);

        // Hand-picked: same plan, but must ask before switching.
        let hand = plan_fallback(
            &streams,
            0,
            SelectionOrigin::HandPicked,
            &StreamPreferences::new(),
            preservation,
        );
        assert!(hand.requires_confirmation);
        assert_eq!(hand.attempts.len(), MAX_FALLBACK_ATTEMPTS);
    }

    // SEL-3: stream identity is URL + request proxy headers, not
    // URL alone — the same URL with fresh credentials is a
    // different playable variant and must survive fallback
    // planning, late merge, and dedup grouping, while an exact
    // identity repeat (header-name case aside) still dedups.
    #[test]
    fn same_url_different_proxy_headers_is_a_distinct_stream() {
        use lighthouse_addon::ProxyHeaders;
        use std::collections::HashMap;
        let with_auth = |addon: &str, name: &str, value: &str| {
            let mut s = stream(addon, "cdn.example.org", "Fixture 1080p WEB-DL");
            s.url = Url::parse("https://cdn.example.org/fixture.mkv").unwrap();
            s.proxy_headers = Some(ProxyHeaders {
                request: HashMap::from([(name.to_owned(), value.to_owned())]),
                response: HashMap::new(),
            });
            s
        };
        let stale = with_auth("a", "Authorization", "Bearer stale");
        let fresh = with_auth("b", "Authorization", "Bearer fresh");
        let exact_repeat = with_auth("d", "authorization", "Bearer stale");
        let other = stream("c", "cdn2.example.org", "Fixture 720p WEB-DL");
        let streams = vec![stale.clone(), fresh.clone(), other, exact_repeat];
        let preservation = PlaybackPreservation {
            position_secs: 0.0,
            audio_language: None,
            subtitle_language: None,
            subtitles_off: false,
        };
        let plan = plan_fallback(
            &streams,
            0,
            SelectionOrigin::Auto,
            &StreamPreferences::new(),
            preservation,
        );
        let planned: Vec<usize> = plan.attempts.iter().map(|a| a.stream_index).collect();
        assert!(
            planned.contains(&1),
            "fresh-header variant planned: {planned:?}"
        );
        assert!(
            !planned.contains(&3),
            "exact identity repeat skipped: {planned:?}"
        );

        let merged = merge_late_streams(
            std::slice::from_ref(&stale),
            &[fresh.clone(), streams[3].clone()],
            &StreamPreferences::new(),
        );
        assert_eq!(
            merged.entries,
            [StreamOrigin::Frozen(0), StreamOrigin::Late(0)]
        );
        assert_eq!(merged.duplicates_dropped, 1);

        let groups = group_streams(&[stale.clone(), fresh], &StreamPreferences::new());
        assert_eq!(
            groups.len(),
            2,
            "distinct variants stay separate: {groups:?}"
        );
        assert!(groups.iter().all(|g| g.tier == DedupTier::Single));
        let groups = group_streams(&[stale, streams[3].clone()], &StreamPreferences::new());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].tier, DedupTier::ExactUrl);
    }

    // SEL-1: the fallback clock starts at the first failure of a
    // sequence — not at playback start — pauses while awaiting
    // confirmation, bounds a stuck-loading attempt, and the total
    // attempt count (initial + fallbacks) never exceeds the cap.
    #[test]
    fn fallback_budget_starts_at_first_failure_not_playback_start() {
        let mut budget = FallbackBudget::new(usize::MAX);
        assert_eq!(budget.max_attempts(), MAX_FALLBACK_ATTEMPTS);
        assert!(budget.record_attempt(0.0));
        budget.record_playing();
        // An hour of successful playback must not consume budget.
        budget.record_failure(3601.0);
        assert!(budget.can_advance(3601.0));
        assert_eq!(budget.elapsed(3601.0), Some(Duration::ZERO));
        assert!(budget.record_attempt(3601.0));
        budget.record_failure(3630.0);
        assert!(budget.can_advance(3630.0));
        assert!(budget.record_attempt(3630.0));
        assert_eq!(budget.attempts_used(), MAX_FALLBACK_ATTEMPTS);
        assert!(!budget.can_advance(3630.0));
        assert!(!budget.record_attempt(3630.0), "total attempts bounded");
    }

    #[test]
    fn fallback_budget_pauses_for_confirmation_and_bounds_loading() {
        // Slow consent: think-time does not consume the budget.
        let mut budget = FallbackBudget::new(3);
        assert!(budget.record_attempt(0.0));
        budget.record_failure(1.0);
        budget.pause(1.0);
        budget.resume(10_000.0);
        assert!(budget.can_advance(10_000.0));
        assert_eq!(budget.elapsed(10_000.0), Some(Duration::ZERO));
        assert!(
            !budget.can_advance(10_061.0),
            "sequence budget still bounds"
        );

        // Stuck loading budgets out even before any failure, and
        // a fallback attempt that hangs is bounded by the sequence.
        let mut stuck = FallbackBudget::new(3);
        assert!(stuck.record_attempt(0.0));
        assert!(!stuck.is_exceeded(60.0));
        assert!(stuck.is_exceeded(61.0));
        assert!(!stuck.can_advance(61.0));

        // Successful playback ends the sequence: a later failure
        // starts a fresh clock (attempts stay total-bounded).
        let mut recovered = FallbackBudget::new(3);
        assert!(recovered.record_attempt(0.0));
        recovered.record_failure(5.0);
        assert!(recovered.record_attempt(5.0));
        recovered.record_playing();
        recovered.record_failure(7200.0);
        assert!(recovered.can_advance(7200.0));

        // Non-finite timestamps fail closed, never unbounded.
        let mut broken = FallbackBudget::new(3);
        assert!(broken.record_attempt(0.0));
        broken.record_failure(f64::NAN);
        assert!(broken.is_exceeded(0.0));
        assert!(!broken.can_advance(0.0));
        assert!(FallbackBudget::new(3).is_exceeded(f64::INFINITY));
    }

    #[test]
    fn fallback_plan_next_after_never_exceeds_attempt_cap() {
        let streams = vec![stream("a", "cdn1.example.org", "Fixture 1080p WEB-DL")];
        let mut plan = plan_fallback(
            &streams,
            0,
            SelectionOrigin::Auto,
            &StreamPreferences::new(),
            PlaybackPreservation {
                position_secs: 0.0,
                audio_language: None,
                subtitle_language: None,
                subtitles_off: false,
            },
        );
        // Even a hand-extended plan (pub field) cannot yield a
        // fourth attempt through next_after.
        while plan.attempts.len() <= MAX_FALLBACK_ATTEMPTS {
            let extra = plan.attempts[0].clone();
            plan.attempts.push(extra);
        }
        assert!(plan.next_after(MAX_FALLBACK_ATTEMPTS - 1).is_some());
        assert!(plan.next_after(MAX_FALLBACK_ATTEMPTS).is_none());
        assert_eq!(plan.budget().max_attempts(), MAX_FALLBACK_ATTEMPTS);
    }

    #[test]
    fn late_results_append_below_frozen_prefix() {
        let frozen = vec![
            stream("a", "cdn1.example.org", "Fixture 720p WEB-DL"),
            stream("a", "cdn1.example.org", "Fixture mystery"),
        ];
        let late = vec![
            stream("b", "cdn2.example.org", "Fixture 2160p WEB-DL"),
            frozen[0].clone(), // exact duplicate of a frozen row
            stream("c", "cdn3.example.org", "Fixture 1080p WEB-DL"),
        ];
        let merged = merge_late_streams(&frozen, &late, &StreamPreferences::new());
        // Frozen prefix untouched even though late 2160p outranks it.
        assert_eq!(
            merged.entries[..2],
            [StreamOrigin::Frozen(0), StreamOrigin::Frozen(1)]
        );
        assert_eq!(
            merged.entries[2..],
            [StreamOrigin::Late(0), StreamOrigin::Late(2)]
        );
        assert_eq!(merged.duplicates_dropped, 1);
    }

    #[test]
    fn subtitle_ranking_language_kind_and_duplicates() {
        let subtitles = vec![
            subtitle("a", "1", "eng", Some("English")),
            subtitle("b", "2", "en", Some("English")), // duplicate identity
            subtitle("a", "3", "ara", Some("Arabic")),
            subtitle("a", "4", "ara", Some("Arabic SDH")),
            subtitle("a", "5", "ara", Some("Arabic commentary")),
            subtitle("a", "6", "ara", Some("Arabic forced")),
        ];
        let preferences = SubtitlePreferences {
            preferred_languages: vec!["ar".into(), "en".into()],
            ..SubtitlePreferences::default()
        };
        let ranked = rank_subtitles(&subtitles, &preferences);
        // Arabic normal first, forced next, SDH, then English,
        // commentary never auto-selected, duplicate sunk last.
        let order: Vec<usize> = ranked.iter().map(|s| s.index).collect();
        assert_eq!(order, [2, 5, 3, 0, 4, 1], "{ranked:?}");
        assert_eq!(ranked[0].language, "ara");
        assert_eq!(ranked[0].kind, SubtitleKind::Normal);
        assert_eq!(ranked[4].kind, SubtitleKind::Commentary);
        assert_eq!(ranked[5].duplicate_of, Some(0));

        // SDH preference flips SDH ahead of normal.
        let sdh = SubtitlePreferences {
            preferred_languages: vec!["ara".into()],
            prefer_sdh: true,
            allow_commentary: false,
        };
        let ranked = rank_subtitles(&subtitles, &sdh);
        assert_eq!(ranked[0].index, 3);
        assert_eq!(ranked[0].kind, SubtitleKind::Sdh);
    }

    // CB-2: file-equivalent duplicates separated in arrival order by
    // a non-equivalent member of the same bucket must still group,
    // and the partition must not depend on arrival order.
    #[test]
    fn dedup_groups_nonadjacent_file_equivalents() {
        let mk = |addon: &str, host: &str, size: u64| {
            let mut s = stream(addon, host, "Fixture 1080p WEB-DL");
            s.filename = Some("Fixture.Movie.2024.1080p.WEB-DL.mkv".into());
            s.video_size = Some(size);
            s
        };
        let a = mk("a", "cdn1.example.org", 1_000_000_000);
        let b = mk("b", "cdn2.example.org", 2_000_000_000);
        let c = mk("c", "cdn3.example.org", 1_005_000_000);
        let prefs = StreamPreferences::new();
        let partition = |streams: &[ResolvedStream]| {
            let mut parts: Vec<Vec<String>> = group_streams(streams, &prefs)
                .iter()
                .map(|g| {
                    let mut members = vec![streams[g.representative].addon_id.clone()];
                    members.extend(g.alternates.iter().map(|&i| streams[i].addon_id.clone()));
                    members.sort();
                    members
                })
                .collect();
            parts.sort();
            parts
        };
        assert_eq!(
            partition(&[a.clone(), b.clone(), c.clone()]),
            [vec!["a".to_owned(), "c".to_owned()], vec!["b".to_owned()]]
        );
        assert_eq!(
            partition(&[a.clone(), b.clone(), c.clone()]),
            partition(&[a, c, b]),
            "grouping partition depends on arrival order"
        );
    }

    #[test]
    fn subtitle_ranking_release_names_sdh_and_variants() {
        // Team 13b: OpenSubtitles-v3-shaped entries — no label,
        // kind markers in the file/release name, threaded
        // encoding/fps carried on the resolved subtitle.
        let mut sdh = subtitle("os", "1", "ara", None);
        sdh.encoding = Some("CP1256".into());
        sdh.fps_milli = Some(23976);
        sdh.release_name = Some("Show.S01E01.1080p.WEB.H264-GRP".into());
        sdh.subtitle_file_name = Some("Show.S01E01.ar.SDH.srt".into());
        let mut full = subtitle("os", "2", "ara", None);
        full.encoding = Some("UTF-8".into());
        full.subtitle_file_name = Some("Show.S01E01.ar.srt".into());
        let mut forced = subtitle("os", "3", "ara", None);
        forced.release_name = Some("Show.S01E01.FORCED.WEB-GRP".into());
        let prefs = SubtitlePreferences {
            preferred_languages: vec!["ar".into()],
            ..SubtitlePreferences::default()
        };
        let subs = vec![sdh.clone(), forced, full];
        let ranked = rank_subtitles(&subs, &prefs);
        let kinds: Vec<SubtitleKind> = ranked.iter().map(|s| s.kind).collect();
        assert_eq!(
            kinds,
            [
                SubtitleKind::Normal,
                SubtitleKind::Forced,
                SubtitleKind::Sdh
            ],
            "SDH from file name sinks below full/forced: {ranked:?}"
        );
        // SDH preference flips it to the top.
        let sdh_prefs = SubtitlePreferences {
            prefer_sdh: true,
            ..prefs.clone()
        };
        let ranked = rank_subtitles(&subs, &sdh_prefs);
        assert_eq!(ranked[0].kind, SubtitleKind::Sdh);
        assert_eq!(subs[ranked[0].index].encoding.as_deref(), Some("CP1256"));
        assert_eq!(subs[ranked[0].index].fps_milli, Some(23976));

        // Variant-preserving: es-419 preference ranks exact
        // variant > generic Spanish > Castilian; the scored
        // language keeps the variant.
        let variants = vec![
            subtitle("a", "es", "es-ES", None),
            subtitle("a", "generic", "spa", None),
            subtitle("a", "latam", "es-419", None),
            subtitle("a", "hant", "zh-Hant", None),
            subtitle("a", "hans", "zh-Hans", None),
        ];
        let prefs = SubtitlePreferences {
            preferred_languages: vec!["es-419".into(), "zh-Hant".into()],
            ..SubtitlePreferences::default()
        };
        let ranked = rank_subtitles(&variants, &prefs);
        let order: Vec<&str> = ranked
            .iter()
            .map(|s| variants[s.index].id.as_str())
            .collect();
        assert_eq!(order, ["latam", "generic", "es", "hant", "hans"]);
        assert_eq!(ranked[0].language, "spa-419");
        assert_eq!(ranked[3].language, "zho-hant");
        assert!(
            ranked.iter().all(|s| s.duplicate_of.is_none()),
            "variants are not duplicates of each other: {ranked:?}"
        );
        // Generic preference treats variants equally (tie-break
        // only), never penalizing an unrequested variant.
        let generic_prefs = SubtitlePreferences {
            preferred_languages: vec!["es".into()],
            ..SubtitlePreferences::default()
        };
        let ranked = rank_subtitles(&variants[..3], &generic_prefs);
        assert!(
            ranked.iter().all(|s| s.score == ranked[0].score),
            "{ranked:?}"
        );
    }

    // CB-3: duplicate identity is (language + URL) OR (language +
    // kind + label); a shared URL duplicates even when labels
    // differ, and duplicates sink below every non-duplicate.
    #[test]
    fn subtitle_duplicate_same_url_different_label_sinks() {
        let prefs = SubtitlePreferences {
            preferred_languages: vec!["en".into()],
            ..SubtitlePreferences::default()
        };
        let mut first = subtitle("a", "1", "en", Some("English"));
        first.url = Url::parse("https://subs.example.org/en.srt").unwrap();
        let mut second = subtitle("b", "2", "eng", Some("English (US)"));
        second.url = Url::parse("https://subs.example.org/en.srt").unwrap();
        let french = subtitle("c", "3", "fr", Some("French"));
        let subtitles = vec![first, second, french];
        let ranked = rank_subtitles(&subtitles, &prefs);
        let duplicate = ranked
            .iter()
            .find(|s| s.duplicate_of.is_some())
            .expect("same language + URL must mark a duplicate");
        assert_eq!(duplicate.duplicate_of, Some(ranked[0].index));
        // Sunk below the non-duplicate French track, not merely
        // penalised into a tie with it.
        assert_eq!(ranked[1].index, 2, "{ranked:?}");
        assert_eq!(ranked[2].index, duplicate.index, "{ranked:?}");

        // Same language + kind + label with different URLs is still
        // a duplicate, and also sinks below non-duplicates.
        let subtitles = vec![
            subtitle("a", "1", "en", Some("English")),
            subtitle("b", "2", "en", Some("English")),
            subtitle("c", "3", "fr", Some("French")),
        ];
        let ranked = rank_subtitles(&subtitles, &prefs);
        assert_eq!(ranked[1].index, 2, "{ranked:?}");
        assert!(ranked[2].duplicate_of.is_some(), "{ranked:?}");
    }

    // CB-4: a label advertising subtitles in a language is not
    // that language's audio (AUD-01); explicit audio still counts.
    #[test]
    fn subtitle_language_label_is_not_audio_language() {
        let audio =
            |name: &str| stream_attributes(&stream("a", "cdn.example.org", name)).audio_languages;
        assert!(audio("Fixture 1080p WEB-DL Arabic subtitles").is_empty());
        assert!(audio("Fixture 1080p WEB-DL ENG SUBS").is_empty());
        assert!(audio("Fixture 1080p WEB-DL Arabic sub").is_empty());
        assert!(audio("Fixture 1080p WEB-DL English captions").is_empty());
        assert!(audio("Fixture 1080p WEB-DL Arabic and English subtitles").is_empty());
        assert!(audio("Fixture 1080p WEB-DL Subtitles: Arabic").is_empty());
        assert_eq!(audio("Fixture 1080p WEB-DL Arabic audio"), ["ara"]);
        assert_eq!(audio("Fixture 1080p WEB-DL ENG"), ["eng"]);
        assert_eq!(
            audio("Fixture 1080p WEB-DL Arabic audio English subtitles"),
            ["ara"]
        );
        assert_eq!(
            audio("Fixture 1080p WEB-DL English subtitles Arabic audio"),
            ["ara"]
        );
    }

    // CB-6: when the original tie keys collide, rank order must
    // still not follow arrival order.
    #[test]
    fn ranking_tie_breaks_on_remaining_identity_fields() {
        let prefs = StreamPreferences::new();
        let mk = |filename: &str| {
            let mut s = stream("a", "cdn.example.org", "Fixture 1080p WEB-DL");
            s.filename = Some(filename.into());
            s
        };
        let streams = vec![mk("alpha.mkv"), mk("beta.mkv")];
        let forward: Vec<String> = rank_streams(&streams, &prefs)
            .iter()
            .map(|s| streams[s.index].filename.clone().unwrap())
            .collect();
        let reversed: Vec<_> = streams.iter().rev().cloned().collect();
        let backward: Vec<String> = rank_streams(&reversed, &prefs)
            .iter()
            .map(|s| reversed[s.index].filename.clone().unwrap())
            .collect();
        assert_eq!(forward, backward);
        assert_eq!(forward, ["alpha.mkv", "beta.mkv"]);

        // Same shape for subtitles: identical addon/id/URL, differing
        // only in label (same canonical language, same score).
        let sub_prefs = SubtitlePreferences {
            preferred_languages: vec!["en".into()],
            ..SubtitlePreferences::default()
        };
        let mk_sub = |label: &str| {
            let mut s = subtitle("a", "1", "en", Some(label));
            s.url = Url::parse("https://subs.example.org/en.srt").unwrap();
            s
        };
        let subtitles = vec![mk_sub("English"), mk_sub("English (US)")];
        let forward: Vec<String> = rank_subtitles(&subtitles, &sub_prefs)
            .iter()
            .map(|s| subtitles[s.index].label.clone().unwrap())
            .collect();
        let reversed: Vec<_> = subtitles.iter().rev().cloned().collect();
        let backward: Vec<String> = rank_subtitles(&reversed, &sub_prefs)
            .iter()
            .map(|s| reversed[s.index].label.clone().unwrap())
            .collect();
        assert_eq!(forward, backward);
    }

    // SEL-2: the pick's why (and its backing reasons) must disclose
    // penalties, not present a penalised pick as a pure endorsement.
    #[test]
    fn recommend_why_discloses_penalties() {
        // Lone camera copy: why names it, reasons carry the penalty.
        let cam_only = vec![stream("a", "cdn.example.org", "Fixture 1080p CAM")];
        let pick = recommend(&cam_only, &StreamPreferences::new()).unwrap();
        assert!(pick.why.contains("1080p"), "{}", pick.why);
        assert!(pick.why.contains("camera copy"), "{}", pick.why);
        assert!(
            pick.reasons
                .iter()
                .any(|r| r.points < 0 && r.text.contains("camera copy")),
            "{:?}",
            pick.reasons
        );

        // DV under HDR-avoid on a 720p display: both penalties show.
        let dv_only = vec![stream("a", "cdn.example.org", "Fixture 2160p WEB-DL DV")];
        let prefs = StreamPreferences {
            hdr: HdrPreference::Avoid,
            display_resolution: Some(720),
            ..StreamPreferences::new()
        };
        let pick = recommend(&dv_only, &prefs).unwrap();
        assert!(pick.why.contains("prefers SDR"), "{}", pick.why);
        assert!(pick.why.contains("above your 720p display"), "{}", pick.why);
        assert_eq!(
            pick.reasons.iter().filter(|r| r.points < 0).count(),
            2,
            "{:?}",
            pick.reasons
        );

        // Penalty still disclosed when three positives fill the why.
        let mut cam = stream("a", "cdn.example.org", "Fixture 1080p CAM Arabic");
        cam.embedded_subtitles = vec![subtitle("a", "1", "ara", Some("Arabic"))];
        let prefs = StreamPreferences {
            preferred_audio_languages: vec!["ar".into()],
            preferred_subtitle_languages: vec!["ar".into()],
            ..StreamPreferences::new()
        };
        let pick = recommend(&[cam], &prefs).unwrap();
        assert!(pick.why.contains("Arabic audio"), "{}", pick.why);
        assert!(pick.why.contains("camera copy"), "{}", pick.why);

        // Clean pick: no penalty language invented.
        let clean = vec![stream("a", "cdn.example.org", "Fixture 1080p WEB-DL")];
        let pick = recommend(&clean, &StreamPreferences::new()).unwrap();
        assert!(!pick.why.contains("camera"), "{}", pick.why);
        assert!(pick.reasons.iter().all(|r| r.points > 0));
    }

    // SEL-12: label scanning is capped per field; tokens past the
    // cap (and a token straddling it) are ignored, conservatively.
    #[test]
    fn label_scan_is_capped() {
        let mut s = stream("a", "cdn.example.org", "Fixture 1080p WEB-DL");
        // Language well past the scan cap is not seen.
        s.name = Some(format!("{} ARA", "x ".repeat(3_000)));
        assert!(stream_attributes(&s).audio_languages.is_empty());
        // The same token inside the cap is seen.
        s.name = Some("Fixture 1080p WEB-DL ARA".into());
        assert_eq!(stream_attributes(&s).audio_languages, ["ara"]);
        // A token straddling the cap must not become a false match:
        // `CAMERA` cut to `CAM` is not a camera copy…
        s.name = Some(format!("{} CAMERA", "x".repeat(4_092)));
        assert!(!stream_attributes(&s).camera_copy);
        // …while a complete `CAM` ending exactly at the cap counts.
        s.name = Some(format!("{} CAM", "x".repeat(4_092)));
        assert!(stream_attributes(&s).camera_copy);
        // Subtitle-context spans stay correct over long lists.
        let audio =
            |name: &str| stream_attributes(&stream("a", "cdn.example.org", name)).audio_languages;
        assert!(audio(&format!("{}SUBS", "ENG AND ".repeat(100))).is_empty());
        assert!(audio(&format!("SUBS {}", "ENG AND ".repeat(100))).is_empty());
        assert!(audio("Fixture Subtitles in Arabic").is_empty());
        assert_eq!(audio("Fixture Arabic in subtitles"), ["ara"]);
        assert!(audio("Fixture ENG AND SUBS ARA").is_empty());
    }

    // SEL-12 perf regression: a hostile 256 KB label (the salvage
    // ceiling) must not stall attributes/recommend. The quadratic
    // scan took seconds at 32 KB in release; capped + linear is
    // milliseconds, so a 2 s bound is generous even in debug.
    #[test]
    fn huge_label_does_not_stall_selection() {
        let mut s = stream("a", "cdn.example.org", "Fixture 1080p WEB-DL");
        s.name = Some("ENG AND ".repeat(32_768));
        s.title = Some("ARA AND ".repeat(32_768));
        let start = std::time::Instant::now();
        let attributes = stream_attributes(&s);
        let pick = recommend(&[s], &StreamPreferences::new()).unwrap();
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "huge label took {:?}",
            start.elapsed()
        );
        assert_eq!(attributes.audio_languages, ["eng", "ara"]);
        assert_eq!(pick.index, 0);
    }

    // SEL-12 residual: the rank tie key must not clone (or compare)
    // a full 256 KB name/title per stream. Compared label prefix is
    // capped at MAX_LABEL_SCAN_BYTES; a difference beyond the cap
    // must not decide order — the next deterministic fields do —
    // while a difference inside the cap keeps the historical
    // lexical (display: ASCII-lowercased) order. Either way the
    // result is permutation-invariant.
    #[test]
    fn huge_label_tie_key_is_bounded_and_order_stable() {
        let prefs = StreamPreferences::new();
        // Identical, salvage-sized title/description on every
        // stream: they must cost neither a clone nor a full
        // comparison per sort step.
        let huge_title = "t".repeat(256 * 1024);
        let mk = |name: String, filename: &str| {
            let mut s = stream("a", "cdn.example.org", "Fixture 1080p WEB-DL");
            s.name = Some(name);
            s.title = Some(huge_title.clone());
            s.description = Some(huge_title.clone());
            s.filename = Some(filename.into());
            s
        };
        let ranked_filenames = |streams: &[ResolvedStream]| -> Vec<String> {
            rank_streams(streams, &prefs)
                .iter()
                .map(|s| streams[s.index].filename.clone().unwrap())
                .collect()
        };
        let assert_stable = |streams: Vec<ResolvedStream>, expected: &[&str]| {
            assert_eq!(ranked_filenames(&streams), expected);
            let reversed: Vec<_> = streams.iter().rev().cloned().collect();
            assert_eq!(ranked_filenames(&reversed), expected);
        };

        // Same capped prefix, same length, differing only beyond
        // the cap (`a` vs `z` past 4 KiB): filename decides, not
        // the beyond-cap bytes and not arrival order.
        let prefix = format!("Fixture 1080p WEB-DL {}", "x".repeat(MAX_LABEL_SCAN_BYTES));
        assert_stable(
            vec![
                mk(format!("{prefix}a"), "beta.mkv"),
                mk(format!("{prefix}z"), "alpha.mkv"),
            ],
            &["alpha.mkv", "beta.mkv"],
        );

        // Same capped prefix, different lengths: the shorter label
        // ranks first even though its beyond-cap bytes (`z`) are
        // lexically after the longer label's (`a…`) and its
        // filename is lexically later too.
        assert_stable(
            vec![
                mk(format!("{prefix}{}", "a".repeat(1_000)), "long.mkv"),
                mk(format!("{prefix}z"), "short.mkv"),
            ],
            &["short.mkv", "long.mkv"],
        );

        // A difference inside the cap keeps historical order:
        // display name compares ASCII-lowercased, so `alpha…`
        // beats `BRAVO…` despite the later filename.
        let padding = "x".repeat(256 * 1024);
        assert_stable(
            vec![
                mk(format!("Fixture 1080p WEB-DL BRAVO {padding}"), "alpha.mkv"),
                mk(format!("Fixture 1080p WEB-DL alpha {padding}"), "beta.mkv"),
            ],
            &["beta.mkv", "alpha.mkv"],
        );

        // Perf: many streams sharing identical 256 KB name/title.
        // Cloning + lowercasing + fully comparing those labels per
        // ranking is attacker-priced work; bounded borrowed keys
        // make each ranking O(streams × cap). 2 s is generous in
        // debug for the bounded path (milliseconds in release).
        let streams: Vec<_> = (0..96)
            .map(|i| mk(padding.clone(), &format!("{i:03}.mkv")))
            .collect();
        let start = std::time::Instant::now();
        for _ in 0..4 {
            let ranked = rank_streams(&streams, &prefs);
            assert_eq!(ranked.len(), streams.len());
            // Filename is the first field that differs, so rank
            // order is filename order every time.
            assert_eq!(
                streams[ranked[0].index].filename.as_deref(),
                Some("000.mkv")
            );
            assert_eq!(
                streams[ranked[95].index].filename.as_deref(),
                Some("095.mkv")
            );
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "ranking huge labels took {:?}",
            start.elapsed()
        );
    }

    // SEL-12 residual: duplicate detection must not clone (or
    // compare) the full normalized label. The label identity is
    // the normalized prefix capped at MAX_LABEL_SCAN_BYTES plus
    // the full length when truncated — the BoundedLabel bound —
    // so identical huge labels still duplicate, a difference
    // inside the cap still distinguishes, and only beyond-cap
    // bytes stop deciding identity. Untruncated labels keep the
    // exact historical normalization (case/whitespace variants
    // duplicate despite different raw lengths).
    #[test]
    fn huge_subtitle_label_duplicate_key_is_bounded() {
        let prefs = SubtitlePreferences {
            preferred_languages: vec!["en".into()],
            ..SubtitlePreferences::default()
        };
        let duplicate_of_second = |a: &str, b: &str| {
            let subtitles = vec![
                subtitle("a", "1", "en", Some(a)),
                subtitle("b", "2", "eng", Some(b)),
            ];
            let ranked = rank_subtitles(&subtitles, &prefs);
            assert_eq!(ranked[0].index, 0, "{ranked:?}");
            ranked[1].duplicate_of
        };

        // Historical normalization, untruncated: case/whitespace
        // variants duplicate even though raw lengths differ.
        assert_eq!(
            duplicate_of_second("  ENGLISH\t (US) ", "english (us)"),
            Some(0)
        );
        assert_eq!(duplicate_of_second("English", "English (US)"), None);

        // Identical salvage-sized labels duplicate.
        let huge = format!("English {}", "word ".repeat(50_000));
        assert_eq!(duplicate_of_second(&huge, &huge), Some(0));

        // Same capped prefix and same full length, differing only
        // beyond the cap: beyond-cap bytes do not decide identity.
        let prefix = format!("English {}", "x ".repeat(MAX_LABEL_SCAN_BYTES));
        assert_eq!(
            duplicate_of_second(&format!("{prefix}alpha"), &format!("{prefix}bravo")),
            Some(0)
        );
        // Same capped prefix, different full length: not duplicates.
        assert_eq!(
            duplicate_of_second(
                &format!("{prefix}alpha"),
                &format!("{prefix}alpha extra words")
            ),
            None
        );
        // A difference inside the cap distinguishes huge labels.
        let tail = "word ".repeat(50_000);
        assert_eq!(
            duplicate_of_second(
                &format!("English alpha {tail}"),
                &format!("English bravo {tail}")
            ),
            None
        );

        // Kind markers are bounded the same way: inside the cap
        // they still classify a huge label, beyond it they do not.
        let kind_of =
            |label: &str| rank_subtitles(&[subtitle("a", "1", "en", Some(label))], &prefs)[0].kind;
        assert_eq!(
            kind_of(&format!("English SDH {}", "word ".repeat(50_000))),
            SubtitleKind::Sdh
        );
        assert_eq!(kind_of(&format!("{prefix} SDH")), SubtitleKind::Normal);

        // Perf: many subtitles sharing an identical 256 KB label.
        // Cloning + normalizing + hashing the full label per
        // subtitle is attacker-priced work; the bounded key makes
        // each ranking O(subtitles × cap). 2 s is generous in
        // debug for the bounded path.
        let subtitles: Vec<_> = (0..64)
            .map(|i| subtitle(&format!("addon{i}"), &i.to_string(), "en", Some(&huge)))
            .collect();
        let start = std::time::Instant::now();
        for _ in 0..4 {
            let ranked = rank_subtitles(&subtitles, &prefs);
            assert_eq!(ranked.len(), subtitles.len());
            assert_eq!(
                ranked.iter().filter(|s| s.duplicate_of.is_some()).count(),
                subtitles.len() - 1
            );
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "ranking huge subtitle labels took {:?}",
            start.elapsed()
        );
    }

    // Team 12: rank/group/fallback/recommend are invariant under
    // every input permutation (not just reversal), keyed by
    // stream identity (addon+URL), never arrival order.
    #[test]
    fn ranking_grouping_fallback_permutation_invariant() {
        let mut a = stream("a", "cdn1.example.org", "Fixture 1080p WEB-DL ENG");
        a.filename = Some("Fixture.Movie.2026.1080p.WEB-DL.mkv".into());
        a.video_size = Some(2_000_000_000);
        let mut b = stream("b", "cdn2.example.org", "Fixture 1080p WEB-DL");
        b.filename = Some("Fixture Movie 2026 1080p WEB-DL.mkv".into());
        b.video_size = Some(2_005_000_000);
        let streams = vec![
            a,
            b,
            stream("c", "cdn3.example.org", "Fixture 720p WEB-DL ARA"),
            stream("d", "cdn4.example.org", "Fixture 2160p CAM"),
            stream("e", "cdn5.example.org", "Fixture mystery"),
        ];
        let prefs = StreamPreferences {
            preferred_audio_languages: vec!["ar".into(), "en".into()],
            ..StreamPreferences::new()
        };
        let identity = |s: &ResolvedStream| format!("{}|{}", s.addon_id, s.url);
        let snapshot = |input: &[ResolvedStream]| {
            let ranked: Vec<String> = rank_streams(input, &prefs)
                .iter()
                .map(|scored| identity(&input[scored.index]))
                .collect();
            let mut groups: Vec<Vec<String>> = group_streams(input, &prefs)
                .iter()
                .map(|group| {
                    let mut members = vec![identity(&input[group.representative])];
                    members.extend(group.alternates.iter().map(|&i| identity(&input[i])));
                    members.sort();
                    members
                })
                .collect();
            groups.sort();
            let pick = recommend(input, &prefs).unwrap();
            let plan = plan_fallback(
                input,
                pick.index,
                SelectionOrigin::Auto,
                &prefs,
                PlaybackPreservation {
                    position_secs: 0.0,
                    audio_language: None,
                    subtitle_language: None,
                    subtitles_off: false,
                },
            );
            let attempts: Vec<String> = plan
                .attempts
                .iter()
                .map(|attempt| identity(&input[attempt.stream_index]))
                .collect();
            (ranked, groups, identity(&input[pick.index]), attempts)
        };
        let expected = snapshot(&streams);
        // All 120 permutations via Heap's algorithm.
        fn permutations<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
            if items.len() <= 1 {
                return vec![items.to_vec()];
            }
            let mut out = Vec::new();
            for (index, item) in items.iter().enumerate() {
                let mut rest = items.to_vec();
                rest.remove(index);
                for mut tail in permutations(&rest) {
                    let mut perm = vec![item.clone()];
                    perm.append(&mut tail);
                    out.push(perm);
                }
            }
            out
        }
        for perm in permutations(&streams) {
            assert_eq!(snapshot(&perm), expected);
        }
    }

    // SEL-4: video_hash groups/vetoes, zero size is unknown,
    // non-Latin filename tokens distinguish files.
    #[test]
    fn dedup_video_hash_zero_size_and_unicode() {
        let prefs = StreamPreferences::new();
        let mk = |addon: &str, host: &str, filename: &str, size: u64, hash: Option<&str>| {
            let mut s = stream(addon, host, "Fixture 1080p WEB-DL");
            s.filename = Some(filename.into());
            s.video_size = Some(size);
            s.video_hash = hash.map(str::to_owned);
            s
        };
        // Differing hashes veto file equivalence (incl. transitively
        // through a hash-less middle member).
        let a = mk(
            "a",
            "cdn1.example.org",
            "Fixture.Movie.2026.mkv",
            2_000_000_000,
            Some("hash-aaa"),
        );
        let mid = mk(
            "b",
            "cdn2.example.org",
            "Fixture.Movie.2026.mkv",
            2_000_000_000,
            None,
        );
        let c = mk(
            "c",
            "cdn3.example.org",
            "Fixture.Movie.2026.mkv",
            2_000_000_000,
            Some("hash-bbb"),
        );
        let groups = group_streams(&[a.clone(), c.clone()], &prefs);
        assert_eq!(groups.len(), 2, "hash mismatch must not merge: {groups:?}");
        let groups = group_streams(&[a, mid, c], &prefs);
        assert!(
            groups.iter().all(|g| g.alternates.len() < 2),
            "transitive hash merge: {groups:?}"
        );
        // Identical hash groups across different filenames.
        let a = mk(
            "a",
            "cdn1.example.org",
            "Alpha.One.2026.mkv",
            2_000_000_000,
            Some(" HASH-AAA "),
        );
        let b = mk(
            "b",
            "cdn2.example.org",
            "Beta.Two.2026.mkv",
            2_000_000_000,
            Some("hash-aaa"),
        );
        let groups = group_streams(&[a, b], &prefs);
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(groups[0].tier, DedupTier::FileEquivalent);
        // Zero size is unknown, not an equal known size.
        let a = mk("a", "cdn1.example.org", "Fixture.Movie.2026.mkv", 0, None);
        let b = mk("b", "cdn2.example.org", "Fixture.Movie.2026.mkv", 0, None);
        assert_eq!(group_streams(&[a, b], &prefs).len(), 2);
        // Non-Latin tokens distinguish.
        let a = mk(
            "a",
            "cdn1.example.org",
            "映画 Alpha 2024.mkv",
            2_000_000_000,
            None,
        );
        let b = mk(
            "b",
            "cdn2.example.org",
            "劇場 Alpha 2024.mkv",
            2_000_000_000,
            None,
        );
        assert_eq!(group_streams(&[a, b], &prefs).len(), 2);
        let c = mk(
            "c",
            "cdn3.example.org",
            "映画 Alpha 2024.mkv",
            2_000_000_000,
            None,
        );
        let a = mk(
            "a",
            "cdn1.example.org",
            "映画 Alpha 2024.mkv",
            2_000_000_000,
            None,
        );
        assert_eq!(group_streams(&[a, c], &prefs).len(), 1);
    }

    // SEL-6/7/8/9/10 residuals: und never matches, codec aliases
    // and badge order, also_from self/dupes, bonus floor,
    // subtitle region identity + on-ledger duplicate penalty,
    // AR/EN label tokens with the subtitle-context guard.
    #[test]
    fn selection_residuals_team12() {
        // AR/EN tokens count as audio; subtitle context still guards.
        let audio =
            |name: &str| stream_attributes(&stream("a", "cdn.example.org", name)).audio_languages;
        assert_eq!(audio("Fixture 1080p WEB-DL AR"), ["ara"]);
        assert_eq!(audio("Fixture 1080p WEB-DL EN"), ["eng"]);
        assert!(audio("Fixture 1080p WEB-DL AR SUBS").is_empty());

        // Blank/und preference and blank embedded lang earn nothing.
        let mut blank = stream("a", "cdn.example.org", "Fixture 1080p WEB-DL");
        blank.embedded_subtitles = vec![subtitle("a", "1", "", None)];
        let prefs = StreamPreferences {
            preferred_subtitle_languages: vec!["".into()],
            ..StreamPreferences::new()
        };
        let ranked = rank_streams(&[blank], &prefs);
        assert!(
            ranked[0].reasons.iter().all(|r| !r.text.contains("UND")),
            "{:?}",
            ranked[0].reasons
        );

        // Codec aliases: supported "x265"/" hevc " keep HEVC eligible.
        let hevc = stream("a", "cdn.example.org", "Fixture 1080p WEB-DL HEVC");
        for supported in ["x265", "H.265", " hevc "] {
            let prefs = StreamPreferences {
                supported_video_codecs: vec![supported.into()],
                ..StreamPreferences::new()
            };
            assert_eq!(
                rank_streams(std::slice::from_ref(&hevc), &prefs)[0].excluded,
                None,
                "{supported}"
            );
        }
        // Badge order never flips codec/audio attributes.
        use crate::streams::StreamBadge;
        for badges in [
            vec![
                StreamBadge::VideoCodec("AV1"),
                StreamBadge::VideoCodec("HEVC"),
                StreamBadge::Audio("AAC"),
                StreamBadge::Audio("Atmos"),
            ],
            vec![
                StreamBadge::Audio("Atmos"),
                StreamBadge::Audio("AAC"),
                StreamBadge::VideoCodec("HEVC"),
                StreamBadge::VideoCodec("AV1"),
            ],
        ] {
            let mut s = stream("a", "cdn.example.org", "Fixture 1080p WEB-DL");
            s.badges = badges;
            let attributes = stream_attributes(&s);
            assert_eq!(attributes.video_codec.value.as_deref(), Some("AV1"));
            assert_eq!(attributes.audio_format.value.as_deref(), Some("Atmos"));
        }

        // also_from self/duplicates earn no corroboration, and
        // attribution order does not decide rank.
        let mut inflated = stream("a", "cdn1.example.org", "Fixture 1080p WEB-DL");
        inflated.also_from = vec!["a".into(), "a".into(), "a".into()];
        let plain = stream("a", "cdn1.example.org", "Fixture 1080p WEB-DL");
        let prefs = StreamPreferences::new();
        assert_eq!(
            rank_streams(&[inflated], &prefs)[0].score,
            rank_streams(&[plain], &prefs)[0].score
        );
        let mut first = stream("a", "cdn1.example.org", "Fixture 1080p WEB-DL");
        first.also_from = vec!["b".into(), "c".into()];
        let mut second = first.clone();
        second.also_from = vec!["c".into(), "b".into(), "b".into()];
        second.filename = Some("beta.mkv".into());
        first.filename = Some("alpha.mkv".into());
        let forward: Vec<String> = rank_streams(&[first.clone(), second.clone()], &prefs)
            .iter()
            .map(|s| {
                [first.clone(), second.clone()][s.index]
                    .filename
                    .clone()
                    .unwrap()
            })
            .collect();
        let backward: Vec<String> = rank_streams(&[second, first], &prefs)
            .iter()
            .map(|s| s.index.to_string())
            .collect();
        assert_eq!(forward, ["alpha.mkv", "beta.mkv"]);
        assert_eq!(backward, ["1", "0"]);

        // Long preference lists: bonus floors positive, no overflow.
        let mut languages: Vec<String> = (0..100_000).map(|i| format!("x{i}")).collect();
        languages.push("ar".into());
        let prefs = StreamPreferences {
            preferred_audio_languages: languages,
            ..StreamPreferences::new()
        };
        let arabic = stream("a", "cdn.example.org", "Fixture 1080p WEB-DL ARA");
        let ranked = rank_streams(&[arabic], &prefs);
        assert!(
            ranked[0]
                .reasons
                .iter()
                .any(|r| r.text == "Arabic audio" && r.points == 10),
            "{:?}",
            ranked[0].reasons
        );

        // Subtitle regions are distinct; duplicate penalty is a reason.
        let sub_prefs = SubtitlePreferences {
            preferred_languages: vec!["en".into()],
            ..SubtitlePreferences::default()
        };
        let regional = vec![
            subtitle("a", "1", "en-US", Some("English")),
            subtitle("b", "2", "en-GB", Some("English")),
        ];
        let ranked = rank_subtitles(&regional, &sub_prefs);
        assert!(
            ranked.iter().all(|s| s.duplicate_of.is_none()),
            "{ranked:?}"
        );
        let dupes = vec![
            subtitle("a", "1", "en", Some("English")),
            subtitle("b", "2", "eng", Some("English")),
        ];
        let ranked = rank_subtitles(&dupes, &sub_prefs);
        let duplicate = ranked.iter().find(|s| s.duplicate_of.is_some()).unwrap();
        assert_eq!(
            duplicate.score,
            duplicate.reasons.iter().map(|r| r.points).sum::<i32>()
        );
        assert!(duplicate
            .reasons
            .iter()
            .any(|r| r.points == -1000 && r.text.contains("duplicate")));
    }
}
