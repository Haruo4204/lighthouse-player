//! Media identity and catalog types: [`MediaKind`], [`MediaId`],
//! [`MediaItem`], [`Season`], and [`Episode`].

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::{require_http_url, require_non_empty, ValidationError, ValidationResult};

/// Longest accepted provider namespace, in chars.
pub const MAX_PROVIDER_CHARS: usize = 64;
/// Longest accepted provider external id, in chars. Real ids are
/// short (`tt0133093`, `movie:603`); this only stops hostile
/// megabyte ids being stored verbatim.
pub const MAX_EXTERNAL_ID_CHARS: usize = 512;
/// Longest accepted display title (item / season / episode), in chars.
pub const MAX_TITLE_CHARS: usize = 512;
/// Longest accepted synopsis / description, in chars.
pub const MAX_DESCRIPTION_CHARS: usize = 8_192;
/// Most genre labels accepted on one item. (The metadata layer
/// normalizes to far fewer; this is the core backstop.)
pub const MAX_GENRES: usize = 32;
/// Longest accepted single genre label, in chars.
pub const MAX_GENRE_CHARS: usize = 128;
/// Longest accepted artwork / avatar URL, in chars.
pub const MAX_URL_CHARS: usize = 2_048;
/// Highest accepted season number (0 = specials). Real series run
/// to dozens of seasons; this only rejects absurd numbering.
pub const MAX_SEASON_NUMBER: u32 = 10_000;
/// Highest accepted episode number within a season. Absolute
/// numbering on long-running daily/anime series reaches five
/// digits, hence the generous bound.
pub const MAX_EPISODE_NUMBER: u32 = 100_000;
/// Longest accepted episode runtime: one week. Anything longer is
/// a broken/hostile provider value, not an episode.
pub const MAX_EPISODE_RUNTIME_SECS: u32 = 7 * 24 * 60 * 60;

/// `true` for characters that must never survive into stored
/// display text: C0/C1 controls and DEL (terminal/log escape
/// injection, NUL truncation) and the bidi embedding/override
/// controls U+202A..=U+202E (title spoofing, e.g. `Safe\u{202e}exe.gpj`
/// rendering reversed). Legitimate RTL text is unaffected: Arabic
/// script, RLM/LRM (U+200E/U+200F), ALM and bidi isolates
/// (U+2066..=U+2069) all pass. Multi-line fields (descriptions)
/// additionally keep tab/newline/carriage-return.
fn is_forbidden_text_char(c: char, multiline: bool) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}')
        || (c.is_control() && !(multiline && matches!(c, '\t' | '\n' | '\r')))
}

/// Rejects forbidden characters (see [`is_forbidden_text_char`])
/// and values over `max_chars`. The error never echoes the
/// rejected value: it may be megabytes long or full of escapes.
pub(crate) fn check_bounded_text(
    field: &'static str,
    value: &str,
    max_chars: usize,
    multiline: bool,
) -> ValidationResult<()> {
    if value.chars().any(|c| is_forbidden_text_char(c, multiline)) {
        return Err(ValidationError::OutOfRange {
            field,
            value: "contains control or bidi-override characters".to_owned(),
        });
    }
    let count = value.chars().count();
    if count > max_chars {
        return Err(ValidationError::OutOfRange {
            field,
            value: format!("{count} chars (max {max_chars})"),
        });
    }
    Ok(())
}

/// [`check_bounded_text`] for an optional field. A present but
/// blank value (`Some("")`, `Some("  ")`) is rejected, not stored:
/// absent means "unknown", and a blank optional is neither — in
/// the details merge it would count as a present value and shadow
/// a richer copy's real description/title (Team 11 meta audit).
/// The metadata mapping layer already drops blank optionals; this
/// is the core backstop for every other construction path.
pub(crate) fn check_optional_text(
    field: &'static str,
    value: Option<&str>,
    max_chars: usize,
    multiline: bool,
) -> ValidationResult<()> {
    match value {
        Some(value) => {
            require_non_empty(field, value)?;
            check_bounded_text(field, value, max_chars, multiline)
        }
        None => Ok(()),
    }
}

/// Bounded, control-free http(s) URL (shape only; the fetch-time
/// egress gate is another layer's job).
pub(crate) fn check_url(field: &'static str, value: &str) -> ValidationResult<()> {
    check_bounded_text(field, value, MAX_URL_CHARS, false)?;
    require_http_url(field, value)
}

/// Lossy title/query folding for search matching (S-2): the one
/// normalization every search surface (metadata ranking, library
/// merge, command palette) must share, so a title findable in one
/// place is findable in all of them. Never use the result for
/// display or storage — it is a match key, not a title.
///
/// Lowercases, keeps alphanumerics, collapses everything else to
/// single spaces, and additionally folds the spelling variation
/// that routinely separates a typed query from a catalog title:
///
/// - Latin diacritics, precomposed and decomposed alike
///   (`Amélie` / `Ame\u{301}lie` / `amelie` all fold to `amelie`;
///   `Straße` → `strasse`, `İstanbul` → `istanbul`). Combining
///   marks are dropped, not turned into spaces.
/// - Arabic harakat/tashkeel and tatweel are dropped
///   (`مُحَمَّد` / `محمــد` → `محمد`), and the routine typing
///   variants fold together: إ/أ/آ/ٱ → ا, ة → ه, ى/ئ → ي,
///   ؤ → و. Arabic-Indic and Extended
///   Arabic-Indic digits fold to ASCII (`١٢٣` / `۱۲۳` → `123`).
/// - Apostrophes join instead of splitting (`L'Été` → `lete`);
///   bidi/format controls vanish rather than splitting words.
///
/// Hand-rolled table instead of a normalization dependency: the
/// core crate stays dependency-lean, and the ranges that matter
/// for titles are small and stable. Scripts without a fold entry
/// still match exactly (lowercased), and decomposed forms of any
/// script benefit from combining-mark stripping.
pub fn normalize_title_for_search(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_was_space = true;
    for ch in text.chars() {
        if is_dropped_for_search(ch) {
            continue;
        }
        for lc in ch.to_lowercase() {
            if is_dropped_for_search(lc) {
                // e.g. İ lowercases to i + combining dot above.
                continue;
            }
            if let Some(folded) = fold_char_for_search(lc) {
                out.push_str(folded);
                last_was_space = false;
            } else if let Some(digit) = fold_digit_for_search(lc) {
                out.push(digit);
                last_was_space = false;
            } else if lc.is_alphanumeric() {
                out.push(lc);
                last_was_space = false;
            } else if !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Characters that vanish in [`normalize_title_for_search`]:
/// combining marks (Latin, Cyrillic, Hebrew points, Arabic
/// harakat and Quranic marks), tatweel, apostrophes, and
/// format/bidi controls. Dropping — rather than spacing — is the
/// point: a decomposed accent must not split its word.
fn is_dropped_for_search(c: char) -> bool {
    matches!(c,
        // Apostrophes join the word (don't → dont, l'été → lete).
        '\'' | '\u{2019}' | '\u{2bc}' | '\u{ff07}'
        // Soft hyphen, ZWNJ/ZWJ, bidi embedding/override/isolate
        // controls, word joiner, BOM: invisible, never a boundary.
        | '\u{ad}' | '\u{200c}' | '\u{200d}'
        | '\u{202a}'..='\u{202e}' | '\u{2060}' | '\u{2066}'..='\u{2069}'
        | '\u{feff}'
        // Combining diacriticals (all blocks) + variation selectors.
        | '\u{300}'..='\u{36f}' | '\u{483}'..='\u{489}'
        | '\u{1ab0}'..='\u{1aff}' | '\u{1dc0}'..='\u{1dff}'
        | '\u{20d0}'..='\u{20ff}' | '\u{fe00}'..='\u{fe0f}'
        | '\u{fe20}'..='\u{fe2f}'
        // Hebrew cantillation/points.
        | '\u{591}'..='\u{5bd}' | '\u{5bf}' | '\u{5c1}'..='\u{5c2}'
        | '\u{5c4}'..='\u{5c7}'
        // Arabic: signs, tatweel, harakat/tanwin/shadda, superscript
        // alef, Quranic annotation marks.
        | '\u{610}'..='\u{61a}' | '\u{640}'
        | '\u{64b}'..='\u{65f}' | '\u{670}' | '\u{674}'
        | '\u{6d6}'..='\u{6dc}' | '\u{6df}'..='\u{6e4}'
        | '\u{6e7}'..='\u{6e8}' | '\u{6ea}'..='\u{6ed}'
        | '\u{8d3}'..='\u{8e2}' | '\u{8e3}'..='\u{8ff}'
    )
}

/// Arabic-Indic / Extended Arabic-Indic / fullwidth digits and
/// fullwidth Latin letters fold to ASCII. Input is already
/// lowercased, so only the lowercase fullwidth range occurs.
fn fold_digit_for_search(c: char) -> Option<char> {
    match c {
        '\u{660}'..='\u{669}' => char::from_digit(c as u32 - 0x660, 10),
        '\u{6f0}'..='\u{6f9}' => char::from_digit(c as u32 - 0x6f0, 10),
        '\u{ff10}'..='\u{ff19}' => char::from_digit(c as u32 - 0xff10, 10),
        '\u{ff41}'..='\u{ff5a}' => char::from_u32(c as u32 - 0xff41 + u32::from(b'a')),
        _ => None,
    }
}

/// Precomposed-letter folds for [`normalize_title_for_search`].
/// Input is already lowercased. Latin groups are the letters whose
/// canonical/compatibility decomposition is the ASCII base plus
/// combining marks, plus the non-decomposing letters (ß, æ, ø, ł…)
/// search users routinely type as their ASCII lookalike.
fn fold_char_for_search(c: char) -> Option<&'static str> {
    Some(match c {
        // Arabic typing variants (see normalize_title_for_search).
        'آ' | 'أ' | 'إ' | 'ٱ' | 'ٲ' | 'ٳ' => "ا",
        'ة' | 'ۃ' | 'ہ' | 'ھ' => "ه",
        'ى' | 'ئ' | 'ی' | 'ے' => "ي",
        'ؤ' => "و",
        'ک' => "ك",
        // Latin, by folded base.
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' | 'ǎ' | 'ǟ' | 'ǡ' | 'ǻ' | 'ȁ' | 'ȃ'
        | 'ȧ' | 'ḁ' | 'ạ' | 'ả' | 'ấ' | 'ầ' | 'ẩ' | 'ẫ' | 'ậ' | 'ắ' | 'ằ' | 'ẳ' | 'ẵ' | 'ặ'
        | 'ª' => "a",
        'æ' | 'ǽ' | 'ǣ' => "ae",
        'ḃ' | 'ḅ' | 'ḇ' => "b",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' | 'ḉ' => "c",
        'ď' | 'ḋ' | 'ḍ' | 'ḏ' | 'ḑ' | 'ḓ' | 'đ' | 'ð' => "d",
        'ǆ' | 'ǳ' => "dz",
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' | 'ȅ' | 'ȇ' | 'ȩ' | 'ḕ' | 'ḗ' | 'ḙ'
        | 'ḛ' | 'ḝ' | 'ẹ' | 'ẻ' | 'ẽ' | 'ế' | 'ề' | 'ể' | 'ễ' | 'ệ' => "e",
        'ḟ' | 'ƒ' => "f",
        'ﬀ' => "ff",
        'ﬃ' => "ffi",
        'ﬄ' => "ffl",
        'ﬁ' => "fi",
        'ﬂ' => "fl",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' | 'ǧ' | 'ǵ' | 'ḡ' => "g",
        'ĥ' | 'ȟ' | 'ḣ' | 'ḥ' | 'ḧ' | 'ḩ' | 'ḫ' | 'ẖ' | 'ħ' => "h",
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ǐ' | 'ȉ' | 'ȋ' | 'ḭ' | 'ḯ' | 'ỉ' | 'ị'
        | 'ı' => "i",
        'ĳ' => "ij",
        'ĵ' | 'ǰ' | 'ⱼ' => "j",
        'ķ' | 'ǩ' | 'ḱ' | 'ḳ' | 'ḵ' | 'ĸ' => "k",
        'ĺ' | 'ļ' | 'ľ' | 'ḷ' | 'ḹ' | 'ḻ' | 'ḽ' | 'ŀ' | 'ł' => "l",
        'ǉ' => "lj",
        'ḿ' | 'ṁ' | 'ṃ' => "m",
        'ñ' | 'ń' | 'ņ' | 'ň' | 'ǹ' | 'ṅ' | 'ṇ' | 'ṉ' | 'ṋ' | 'ŉ' | 'ŋ' => "n",
        'ǌ' => "nj",
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ō' | 'ŏ' | 'ő' | 'ơ' | 'ǒ' | 'ǫ' | 'ǭ' | 'ȍ' | 'ȏ' | 'ȫ'
        | 'ȭ' | 'ȯ' | 'ȱ' | 'ṍ' | 'ṏ' | 'ṑ' | 'ṓ' | 'ọ' | 'ỏ' | 'ố' | 'ồ' | 'ổ' | 'ỗ' | 'ộ'
        | 'ớ' | 'ờ' | 'ở' | 'ỡ' | 'ợ' | 'ø' | 'ǿ' | 'º' => "o",
        'œ' => "oe",
        'ṕ' | 'ṗ' => "p",
        'ŕ' | 'ŗ' | 'ř' | 'ȑ' | 'ȓ' | 'ṙ' | 'ṛ' | 'ṝ' | 'ṟ' => "r",
        'ś' | 'ŝ' | 'ş' | 'š' | 'ſ' | 'ș' | 'ṡ' | 'ṣ' | 'ṥ' | 'ṧ' | 'ṩ' | 'ẛ' => {
            "s"
        }
        'ß' => "ss",
        'ﬅ' | 'ﬆ' => "st",
        'ţ' | 'ť' | 'ț' | 'ṫ' | 'ṭ' | 'ṯ' | 'ṱ' | 'ẗ' | 'ŧ' => "t",
        'þ' => "th",
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'ư' | 'ǔ' | 'ǖ' | 'ǘ' | 'ǚ'
        | 'ǜ' | 'ȕ' | 'ȗ' | 'ṳ' | 'ṵ' | 'ṷ' | 'ṹ' | 'ṻ' | 'ụ' | 'ủ' | 'ứ' | 'ừ' | 'ử' | 'ữ'
        | 'ự' => "u",
        'ṽ' | 'ṿ' => "v",
        'ŵ' | 'ẁ' | 'ẃ' | 'ẅ' | 'ẇ' | 'ẉ' | 'ẘ' => "w",
        'ẋ' | 'ẍ' => "x",
        'ý' | 'ÿ' | 'ŷ' | 'ȳ' | 'ẏ' | 'ẙ' | 'ỳ' | 'ỵ' | 'ỷ' | 'ỹ' => "y",
        'ź' | 'ż' | 'ž' | 'ẑ' | 'ẓ' | 'ẕ' => "z",
        // Greek tonos/dialytika and Cyrillic breve/diaeresis letters:
        // the precomposed equivalents of what mark-stripping does
        // to their decomposed forms.
        'ά' => "α",
        'έ' => "ε",
        'ή' => "η",
        'ί' | 'ϊ' | 'ΐ' => "ι",
        'ό' => "ο",
        'ύ' | 'ϋ' | 'ΰ' => "υ",
        'ώ' => "ω",
        'ё' | 'ѐ' => "е",
        'й' | 'ѝ' => "и",
        'ї' => "і",
        'ў' => "у",
        _ => return None,
    })
}

/// What sort of thing a catalog entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    /// A single feature-length (or short) film.
    Movie,
    /// A TV series; its playable units are episodes.
    Series,
    /// One episode of a series, when addressed as its own catalog entry.
    Episode,
    /// A live / linear channel (e.g. from an authorized IPTV provider).
    Channel,
}

impl MediaKind {
    /// Stable lowercase identifier, as stored in the database and JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            MediaKind::Movie => "movie",
            MediaKind::Series => "series",
            MediaKind::Episode => "episode",
            MediaKind::Channel => "channel",
        }
    }
}

impl fmt::Display for MediaKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MediaKind {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "movie" => Ok(MediaKind::Movie),
            "series" => Ok(MediaKind::Series),
            "episode" => Ok(MediaKind::Episode),
            "channel" => Ok(MediaKind::Channel),
            other => Err(ValidationError::OutOfRange {
                field: "media kind",
                // Truncated: never echo an unbounded hostile value.
                value: other.chars().take(64).collect(),
            }),
        }
    }
}

/// Provider-scoped identifier for a catalog entry.
///
/// The same film may be known to several metadata providers; the provider
/// name (e.g. `"imdb"`, `"tmdb"`) plus that provider's own id (e.g.
/// `"tt0133093"`) together form the identity used across the app and as the
/// composite primary key in the database. Serializes as an object
/// (`{"provider": "imdb", "external_id": "tt0133093"}`) and displays as
/// `imdb:tt0133093`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MediaId {
    /// Metadata provider namespace, lowercase alphanumeric / `-` / `_`.
    pub provider: String,
    /// The provider's identifier for the entry.
    pub external_id: String,
}

impl MediaId {
    /// Creates a validated [`MediaId`].
    pub fn new(
        provider: impl Into<String>,
        external_id: impl Into<String>,
    ) -> ValidationResult<Self> {
        let id = Self {
            provider: provider.into(),
            external_id: external_id.into(),
        };
        id.validate()?;
        Ok(id)
    }

    /// Convenience constructor for IMDb ids, e.g. `MediaId::imdb("tt0133093")`.
    pub fn imdb(external_id: impl Into<String>) -> ValidationResult<Self> {
        Self::new("imdb", external_id)
    }

    /// Parses the `provider:external_id` display form.
    ///
    /// Only the first `:` separates the parts, so external ids may
    /// themselves contain colons.
    pub fn parse(s: &str) -> ValidationResult<Self> {
        let (provider, external_id) = s
            .split_once(':')
            .ok_or_else(|| ValidationError::InvalidMediaId("missing ':' separator".to_owned()))?;
        Self::new(provider, external_id)
    }

    /// Checks the invariants [`MediaId::new`] enforces. Call this after
    /// deserializing untrusted input, since serde bypasses the constructor.
    pub fn validate(&self) -> ValidationResult<()> {
        // Error messages never echo the id: it is untrusted and
        // may be megabytes long or carry terminal escapes.
        let provider_ok = !self.provider.is_empty()
            && self.provider.len() <= MAX_PROVIDER_CHARS
            && self
                .provider
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
        if !provider_ok {
            return Err(ValidationError::InvalidMediaId("bad provider".to_owned()));
        }
        let external_ok = !self.external_id.is_empty()
            && self.external_id.chars().count() <= MAX_EXTERNAL_ID_CHARS
            && !self
                .external_id
                .chars()
                .any(|c| c.is_whitespace() || is_forbidden_text_char(c, false));
        if !external_ok {
            return Err(ValidationError::InvalidMediaId(
                "bad external id".to_owned(),
            ));
        }
        Ok(())
    }
}

impl fmt::Display for MediaId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.provider, self.external_id)
    }
}

impl FromStr for MediaId {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Media identity under the ID-alias model: **the requested ID is
/// the library key**.
///
/// Metadata is requested under some ID (the one a catalog, search
/// result, or the user handed us), but the response may carry a
/// different ID of its own — the known dirty case is meta requested
/// by IMDb `tt…` returning `meta.id = tmdb:…`. Trusting the returned
/// ID as the key silently re-keys the item: favorites, playback
/// progress, collections, and dismissals saved under the requested
/// ID no longer match, so the library "loses" the item and progress
/// resets. (This is a real, long-standing failure mode in the addon
/// ecosystem; see `docs/STREMIO_ISSUE_INTELLIGENCE.md` SPI-14.)
///
/// The rule, enforced by this type plus
/// `lighthouse_db::Database::upsert_media_item_for_request`:
///
/// - [`requested_id`](Self::requested_id) is the one and only
///   library key. Media rows, favorites, progress, collections, and
///   dismissals are keyed by it, always.
/// - [`metadata_id`](Self::metadata_id) is the ID the metadata
///   response claimed, kept only as an *alias* for diagnostics (and,
///   if a future feature needs lookup-by-alias, for a future alias
///   table — see `docs/DATABASE_SCHEMA.md`). It is never a key, and
///   it is not persisted today: existing tables suffice to keep
///   library state stable without storing it.
/// - Canonicalizing an item ([`canonical_item`](Self::canonical_item))
///   rewrites its `id` to the requested ID while keeping every other
///   metadata field, so re-fetching under a differing alias updates
///   the same row instead of creating a second one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MediaIdentity {
    /// The ID metadata was requested under. This is the library key.
    pub requested_id: MediaId,
    /// The ID the metadata response claimed, if it supplied one.
    /// An alias only — never a library/progress key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_id: Option<MediaId>,
}

impl MediaIdentity {
    /// Identity for a request whose response claimed `metadata_id`
    /// (pass the returned item's own id; `None` if it claimed none).
    pub fn new(requested_id: MediaId, metadata_id: Option<MediaId>) -> Self {
        Self {
            requested_id,
            metadata_id,
        }
    }

    /// Identity when no metadata response is involved (local items,
    /// catalog entries taken at face value).
    pub fn requested_only(requested_id: MediaId) -> Self {
        Self::new(requested_id, None)
    }

    /// The library key: always the requested ID.
    pub fn library_id(&self) -> &MediaId {
        &self.requested_id
    }

    /// The differing metadata ID, if the response claimed an ID
    /// other than the requested one. `None` when it agreed (or
    /// claimed none) — i.e. there is no alias to note.
    pub fn alias_id(&self) -> Option<&MediaId> {
        self.metadata_id
            .as_ref()
            .filter(|metadata_id| *metadata_id != &self.requested_id)
    }

    /// `true` when the metadata response claimed a different ID
    /// than the one requested.
    pub fn is_aliased(&self) -> bool {
        self.alias_id().is_some()
    }

    /// The item as it must be stored: same metadata, `id` rewritten
    /// to the requested (library) ID. This is the step that keeps
    /// favorites/progress keyed by the requested ID attached across
    /// re-fetches whose alias differs.
    pub fn canonical_item(&self, item: &MediaItem) -> MediaItem {
        let mut canonical = item.clone();
        canonical.id = self.requested_id.clone();
        canonical
    }

    /// [`canonical_item`](Self::canonical_item) for an episode row:
    /// `series_id` rewritten to the requested (library) ID, so
    /// episodes from an aliased meta response attach to the same
    /// series row as favorites/progress. Callers previously
    /// open-coded this rewrite at each details boundary; the alias
    /// model owns it here so no boundary can forget it.
    pub fn canonical_episode(&self, episode: &Episode) -> Episode {
        let mut canonical = episode.clone();
        canonical.series_id = self.requested_id.clone();
        canonical
    }

    /// [`canonical_item`](Self::canonical_item) for a season row.
    pub fn canonical_season(&self, season: &Season) -> Season {
        let mut canonical = season.clone();
        canonical.series_id = self.requested_id.clone();
        canonical
    }

    /// Validates both IDs. Call after deserializing untrusted input.
    pub fn validate(&self) -> ValidationResult<()> {
        self.requested_id.validate()?;
        if let Some(metadata_id) = &self.metadata_id {
            metadata_id.validate()?;
        }
        Ok(())
    }
}

/// One catalog entry: a movie, series, episode, or channel, with the
/// display metadata the UI needs. Artwork is kept as plain URL strings;
/// downloading/caching artwork is another layer's job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaItem {
    /// Provider-scoped identity.
    pub id: MediaId,
    /// Movie / series / episode / channel.
    pub kind: MediaKind,
    /// Display title.
    pub title: String,
    /// Release (or first-air) year, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u16>,
    /// Genre labels, e.g. `["Sci-Fi", "Action"]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub genres: Vec<String>,
    /// Portrait poster artwork URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster_url: Option<String>,
    /// Wide backdrop artwork URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backdrop_url: Option<String>,
    /// Synopsis / overview text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Community rating on a 0.0–10.0 scale, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<f32>,
}

impl MediaItem {
    /// Creates an item with only the required fields; fill the rest via the
    /// public fields or struct-update syntax.
    pub fn new(id: MediaId, kind: MediaKind, title: impl Into<String>) -> Self {
        Self {
            id,
            kind,
            title: title.into(),
            year: None,
            genres: Vec::new(),
            poster_url: None,
            backdrop_url: None,
            description: None,
            rating: None,
        }
    }

    /// Validates id, bounded/control-free title, genres and
    /// description, year, rating, and artwork URLs.
    pub fn validate(&self) -> ValidationResult<()> {
        self.id.validate()?;
        require_non_empty("title", &self.title)?;
        check_bounded_text("title", &self.title, MAX_TITLE_CHARS, false)?;
        if self.genres.len() > MAX_GENRES {
            return Err(ValidationError::OutOfRange {
                field: "genres",
                value: format!("{} genres (max {MAX_GENRES})", self.genres.len()),
            });
        }
        for genre in &self.genres {
            require_non_empty("genre", genre)?;
            check_bounded_text("genre", genre, MAX_GENRE_CHARS, false)?;
        }
        check_optional_text(
            "description",
            self.description.as_deref(),
            MAX_DESCRIPTION_CHARS,
            true,
        )?;
        if let Some(year) = self.year {
            // 1888: earliest surviving motion picture. 2100: generous
            // allowance for announced future releases.
            if !(1888..=2100).contains(&year) {
                return Err(ValidationError::OutOfRange {
                    field: "year",
                    value: year.to_string(),
                });
            }
        }
        if let Some(rating) = self.rating {
            if !rating.is_finite() || !(0.0..=10.0).contains(&rating) {
                return Err(ValidationError::OutOfRange {
                    field: "rating",
                    value: rating.to_string(),
                });
            }
        }
        if let Some(url) = &self.poster_url {
            check_url("poster_url", url)?;
        }
        if let Some(url) = &self.backdrop_url {
            check_url("backdrop_url", url)?;
        }
        Ok(())
    }
}

/// One season of a series. Season `0` conventionally means specials.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Season {
    /// The series this season belongs to.
    pub series_id: MediaId,
    /// Season number (0 = specials).
    pub number: u32,
    /// Season title, if the provider gives one (e.g. "Book One").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Season poster artwork URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster_url: Option<String>,
}

impl Season {
    /// Creates a season with no optional metadata.
    pub fn new(series_id: MediaId, number: u32) -> Self {
        Self {
            series_id,
            number,
            title: None,
            poster_url: None,
        }
    }

    /// Validates the series id, season number bound, title, and
    /// poster URL.
    pub fn validate(&self) -> ValidationResult<()> {
        self.series_id.validate()?;
        if self.number > MAX_SEASON_NUMBER {
            return Err(ValidationError::OutOfRange {
                field: "season_number",
                value: self.number.to_string(),
            });
        }
        check_optional_text("title", self.title.as_deref(), MAX_TITLE_CHARS, false)?;
        if let Some(url) = &self.poster_url {
            check_url("poster_url", url)?;
        }
        Ok(())
    }
}

/// One episode of a series, addressed by (series, season, episode) rather
/// than by its own provider id, since providers are inconsistent about
/// episode-level ids.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Episode {
    /// The series this episode belongs to.
    pub series_id: MediaId,
    /// Season number (0 = specials).
    pub season_number: u32,
    /// Episode number within the season, starting at 1.
    pub episode_number: u32,
    /// Episode title.
    pub title: String,
    /// Episode synopsis.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Runtime in seconds, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_secs: Option<u32>,
    /// First-air date as an ISO `YYYY-MM-DD` string, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub air_date: Option<String>,
    /// Episode still / thumbnail artwork URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_url: Option<String>,
}

impl Episode {
    /// Creates an episode with only the required fields.
    pub fn new(
        series_id: MediaId,
        season_number: u32,
        episode_number: u32,
        title: impl Into<String>,
    ) -> Self {
        Self {
            series_id,
            season_number,
            episode_number,
            title: title.into(),
            description: None,
            runtime_secs: None,
            air_date: None,
            thumbnail_url: None,
        }
    }

    /// Compact key such as `s01e02`, used to distinguish per-episode rows
    /// (e.g. playback progress) from the series-level row.
    pub fn key(&self) -> String {
        episode_key(self.season_number, self.episode_number)
    }

    /// Validates ids, numbering/runtime/air-date bounds,
    /// bounded/control-free title and description, and the
    /// thumbnail URL.
    pub fn validate(&self) -> ValidationResult<()> {
        self.series_id.validate()?;
        require_non_empty("title", &self.title)?;
        check_bounded_text("title", &self.title, MAX_TITLE_CHARS, false)?;
        check_optional_text(
            "description",
            self.description.as_deref(),
            MAX_DESCRIPTION_CHARS,
            true,
        )?;
        if self.season_number > MAX_SEASON_NUMBER {
            return Err(ValidationError::OutOfRange {
                field: "season_number",
                value: self.season_number.to_string(),
            });
        }
        if self.episode_number == 0 || self.episode_number > MAX_EPISODE_NUMBER {
            return Err(ValidationError::OutOfRange {
                field: "episode_number",
                value: self.episode_number.to_string(),
            });
        }
        if let Some(runtime) = self.runtime_secs {
            if runtime == 0 || runtime > MAX_EPISODE_RUNTIME_SECS {
                return Err(ValidationError::OutOfRange {
                    field: "runtime_secs",
                    value: runtime.to_string(),
                });
            }
        }
        if let Some(air_date) = &self.air_date {
            check_air_date(air_date)?;
        }
        if let Some(url) = &self.thumbnail_url {
            check_url("thumbnail_url", url)?;
        }
        Ok(())
    }
}

/// Strict `YYYY-MM-DD` calendar date, year in the same
/// 1888..=2100 window as [`MediaItem::year`]. Shape alone is not
/// enough: `2024-99-99` must not be stored and displayed as a date.
fn check_air_date(value: &str) -> ValidationResult<()> {
    let invalid = || ValidationError::OutOfRange {
        field: "air_date",
        // Never echo the rejected value.
        value: "not a YYYY-MM-DD calendar date".to_owned(),
    };
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return Err(invalid());
    }
    let mut parts = [0u32; 3];
    for (part, range) in [(0, 0..4), (1, 5..7), (2, 8..10)] {
        for &byte in &bytes[range] {
            if !byte.is_ascii_digit() {
                return Err(invalid());
            }
            parts[part] = parts[part] * 10 + u32::from(byte - b'0');
        }
    }
    let (year, month, day) = (parts[0], parts[1], parts[2]);
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return Err(invalid()),
    };
    if !(1888..=2100).contains(&year) || day == 0 || day > days_in_month {
        return Err(invalid());
    }
    Ok(())
}

/// Parse an addon `runtime` string into seconds, or `None` when
/// it does not unambiguously say one (Team 11 meta audit: live
/// meta responses carry `runtime: "2h16min"` on a movie and
/// `"24 min"` per episode, and core had no vocabulary for either
/// — [`Episode::runtime_secs`] exists but nothing could fill it).
///
/// Accepted: one to three `<number><unit>` components in
/// descending order (`h`/`hr`/`hrs`/`hour`/`hours`,
/// `m`/`min`/`mins`/`minute`/`minutes`,
/// `s`/`sec`/`secs`/`second`/`seconds`), glued or space-separated
/// (`"2h16min"`, `"2h 16m"`, `"136 min"`, `"45m"`, `"90s"`), and
/// the clock form `"H:MM:SS"`. A subordinate component must be
/// under 60 (`"1h90m"` is dirty data, not 2h30m — inventing the
/// normalization would also accept `"1h999m"`); a lone component
/// may exceed 59 (`"90 min"`). Rejected: bare numbers (unit
/// unknown — minutes or seconds?), two-part clocks (`"1:36"` is
/// H:MM or MM:SS), ranges, decimals, zero, and anything past
/// [`MAX_EPISODE_RUNTIME_SECS`]. Never guesses: a wrong runtime
/// drives progress/finished math, an absent one only hides a
/// label.
pub fn parse_runtime_secs(raw: &str) -> Option<u32> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 32 {
        return None;
    }
    // Clock form H:MM:SS (exactly three numeric parts).
    if raw.contains(':') {
        let mut parts = raw.split(':');
        let (h, m, s) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() {
            return None;
        }
        let parse = |part: &str| -> Option<u32> {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            part.parse().ok()
        };
        let (h, m, s) = (parse(h)?, parse(m)?, parse(s)?);
        if m >= 60 || s >= 60 {
            return None;
        }
        return bounded_runtime(h.checked_mul(3600)?.checked_add(m * 60 + s)?);
    }
    // Unit components, descending h > m > s, each at most once.
    let bytes = raw.as_bytes();
    let mut index = 0;
    let mut total: u32 = 0;
    let mut last_rank: Option<u8> = None; // 0=h, 1=m, 2=s
    let mut components = 0;
    while index < bytes.len() {
        while index < bytes.len() && matches!(bytes[index], b' ' | b'\t') {
            index += 1;
        }
        if index == bytes.len() {
            break;
        }
        let start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if start == index {
            return None;
        }
        let value: u32 = raw[start..index].parse().ok()?;
        while index < bytes.len() && matches!(bytes[index], b' ' | b'\t') {
            index += 1;
        }
        let unit_start = index;
        while index < bytes.len() && bytes[index].is_ascii_alphabetic() {
            index += 1;
        }
        let (rank, multiplier) = match raw[unit_start..index].to_ascii_lowercase().as_str() {
            "h" | "hr" | "hrs" | "hour" | "hours" => (0, 3600),
            "m" | "min" | "mins" | "minute" | "minutes" => (1, 60),
            "s" | "sec" | "secs" | "second" | "seconds" => (2, 1),
            _ => return None,
        };
        if last_rank.is_some_and(|last| rank <= last) {
            return None;
        }
        // Subordinate components are clock fields, not quantities.
        if last_rank.is_some() && value >= 60 {
            return None;
        }
        last_rank = Some(rank);
        components += 1;
        total = total.checked_add(value.checked_mul(multiplier)?)?;
    }
    if components == 0 {
        return None;
    }
    bounded_runtime(total)
}

fn bounded_runtime(secs: u32) -> Option<u32> {
    (secs > 0 && secs <= MAX_EPISODE_RUNTIME_SECS).then_some(secs)
}

/// Formats a season/episode pair as a compact key, e.g. `s01e02`.
///
/// The empty string is reserved (by the database layer) for "not an
/// episode", so this always returns a non-empty string.
pub fn episode_key(season_number: u32, episode_number: u32) -> String {
    format!("s{season_number:02}e{episode_number:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_id_round_trip_and_parse() {
        let id = MediaId::imdb("tt0133093").unwrap();
        assert_eq!(id.to_string(), "imdb:tt0133093");
        assert_eq!(MediaId::parse("imdb:tt0133093").unwrap(), id);
        // External ids may contain further colons.
        let odd = MediaId::parse("local:disk1:movie.mkv").unwrap();
        assert_eq!(odd.external_id, "disk1:movie.mkv");
    }

    #[test]
    fn media_id_rejects_bad_input() {
        assert!(MediaId::new("", "tt1").is_err());
        assert!(MediaId::new("IMDB", "tt1").is_err());
        assert!(MediaId::new("imdb", "").is_err());
        assert!(MediaId::new("imdb", "tt 1").is_err());
        assert!(MediaId::parse("no-colon-here").is_err());
    }

    #[test]
    fn media_kind_str_round_trip() {
        for kind in [
            MediaKind::Movie,
            MediaKind::Series,
            MediaKind::Episode,
            MediaKind::Channel,
        ] {
            assert_eq!(MediaKind::from_str(kind.as_str()).unwrap(), kind);
        }
        assert!(MediaKind::from_str("book").is_err());
    }

    #[test]
    fn media_item_validation() {
        let mut item = MediaItem::new(
            MediaId::imdb("tt0133093").unwrap(),
            MediaKind::Movie,
            "The Matrix",
        );
        item.year = Some(1999);
        item.rating = Some(8.7);
        item.poster_url = Some("https://example.com/matrix.jpg".to_owned());
        assert!(item.validate().is_ok());

        item.rating = Some(11.0);
        assert!(item.validate().is_err());
        item.rating = Some(8.7);
        item.year = Some(1200);
        assert!(item.validate().is_err());
        item.year = Some(1999);
        item.poster_url = Some("file:///etc/passwd".to_owned());
        assert!(item.validate().is_err());
        item.poster_url = None;
        item.title = "   ".to_owned();
        assert!(item.validate().is_err());
    }

    #[test]
    fn media_item_serde_round_trip() {
        let mut item = MediaItem::new(
            MediaId::imdb("tt0133093").unwrap(),
            MediaKind::Movie,
            "The Matrix",
        );
        item.genres = vec!["Sci-Fi".to_owned()];
        let json = serde_json::to_string(&item).unwrap();
        assert!(json.contains("\"kind\":\"movie\""));
        let back: MediaItem = serde_json::from_str(&json).unwrap();
        assert_eq!(back, item);
    }

    #[test]
    fn media_identity_requested_id_is_library_key() {
        let requested = MediaId::imdb("tt0133093").unwrap();
        let claimed = MediaId::new("tmdb", "movie:603").unwrap();
        let identity = MediaIdentity::new(requested.clone(), Some(claimed.clone()));
        assert_eq!(identity.library_id(), &requested);
        assert_eq!(identity.alias_id(), Some(&claimed));
        assert!(identity.is_aliased());

        // Canonicalizing rewrites only the id; metadata survives.
        let returned = MediaItem::new(claimed.clone(), MediaKind::Movie, "The Matrix");
        let canonical = identity.canonical_item(&returned);
        assert_eq!(canonical.id, requested);
        assert_eq!(canonical.title, "The Matrix");

        // Episodes/seasons canonicalize the same way (Team 11).
        let episode = Episode::new(claimed.clone(), 1, 2, "Ep");
        assert_eq!(identity.canonical_episode(&episode).series_id, requested);
        let season = Season::new(claimed, 1);
        assert_eq!(identity.canonical_season(&season).series_id, requested);

        // Agreement (or no claimed id) is not an alias.
        let agreeing = MediaIdentity::new(requested.clone(), Some(requested.clone()));
        assert_eq!(agreeing.alias_id(), None);
        assert!(!agreeing.is_aliased());
        let bare = MediaIdentity::requested_only(requested);
        assert_eq!(bare.alias_id(), None);
        assert!(bare.validate().is_ok());
    }

    #[test]
    fn normalize_title_for_search_folds_latin_diacritics() {
        // S-2: undiacritized and accented spellings fold together,
        // precomposed and decomposed alike; the combining mark
        // vanishes instead of becoming a space.
        assert_eq!(normalize_title_for_search("Amélie"), "amelie");
        assert_eq!(normalize_title_for_search("AMELIE"), "amelie");
        assert_eq!(normalize_title_for_search("Ame\u{301}lie"), "amelie");
        assert_eq!(normalize_title_for_search("Straße"), "strasse");
        assert_eq!(normalize_title_for_search("İstanbul"), "istanbul");
        assert_eq!(normalize_title_for_search("Café"), "cafe");
        assert_eq!(normalize_title_for_search("Naïve"), "naive");
        assert_eq!(normalize_title_for_search("Zürich"), "zurich");
        assert_eq!(normalize_title_for_search("Łódź"), "lodz");
        assert_eq!(normalize_title_for_search("Œuvre"), "oeuvre");
        assert_eq!(normalize_title_for_search("Æsop"), "aesop");
        assert_eq!(normalize_title_for_search("Señor"), "senor");
        assert_eq!(normalize_title_for_search("Björk"), "bjork");
        assert_eq!(normalize_title_for_search("Résumé"), "resume");
        // Apostrophes join; other punctuation collapses to spaces.
        assert_eq!(normalize_title_for_search("L'Été"), "lete");
        assert_eq!(
            normalize_title_for_search("Spider-Man:  Homecoming!"),
            "spider man homecoming"
        );
        // Distinct titles stay distinct; marks alone normalize away.
        assert_ne!(
            normalize_title_for_search("Amélie"),
            normalize_title_for_search("Amelia")
        );
        assert_eq!(normalize_title_for_search("\u{301}"), "");
        assert_eq!(normalize_title_for_search("  "), "");
    }

    #[test]
    fn normalize_title_for_search_folds_arabic() {
        // S-2: harakat (tashkeel) stripped, routine typing variants
        // folded, tatweel dropped, Arabic-Indic digits to ASCII.
        assert_eq!(normalize_title_for_search("مُحَمَّد"), "محمد");
        assert_eq!(normalize_title_for_search("السَّلَام"), "السلام");
        assert_eq!(
            normalize_title_for_search("مدرسة"),
            normalize_title_for_search("مدرسه")
        );
        assert_eq!(
            normalize_title_for_search("على"),
            normalize_title_for_search("علي")
        );
        assert_eq!(normalize_title_for_search("إسلام"), "اسلام");
        assert_eq!(normalize_title_for_search("أحمد"), "احمد");
        assert_eq!(normalize_title_for_search("آمنة"), "امنه");
        assert_eq!(normalize_title_for_search("رئيس"), "رييس");
        assert_eq!(normalize_title_for_search("مؤمن"), "مومن");
        assert_eq!(normalize_title_for_search("محمــد"), "محمد");
        assert_eq!(normalize_title_for_search("١٢٣"), "123");
        assert_eq!(normalize_title_for_search("۱۲۳"), "123");
        assert_eq!(normalize_title_for_search("الجزء ٢"), "الجزء 2");
        assert_ne!(
            normalize_title_for_search("محمد"),
            normalize_title_for_search("أحمد")
        );
        assert_eq!(normalize_title_for_search("\u{64b}\u{651}"), "");
    }

    #[test]
    fn parse_runtime_secs_live_forms_and_dirty_rejection() {
        // Live meta forms (Team 11, 2026-12-28): TMDB movie
        // "2h16min", Kitsu episode "24 min".
        assert_eq!(parse_runtime_secs("2h16min"), Some(8_160));
        assert_eq!(parse_runtime_secs("24 min"), Some(1_440));
        assert_eq!(parse_runtime_secs("136 min"), Some(8_160));
        assert_eq!(parse_runtime_secs("2h 16m"), Some(8_160));
        assert_eq!(parse_runtime_secs("1h"), Some(3_600));
        assert_eq!(parse_runtime_secs("90 min"), Some(5_400));
        assert_eq!(parse_runtime_secs("1h30m15s"), Some(5_415));
        assert_eq!(parse_runtime_secs("2:16:00"), Some(8_160));
        assert_eq!(parse_runtime_secs(" 45m "), Some(2_700));
        assert_eq!(parse_runtime_secs("2h\t16m"), Some(8_160));
        // Ambiguous/dirty: never guess a runtime.
        for raw in [
            "",
            "136",
            "1:36",
            "2:99:00",
            "1h90m",
            "24-26 min",
            "1.5h",
            "0 min",
            "0h0m",
            "16m2h",
            "2h2h",
            "999999h",
            "unknown",
            "-24 min",
        ] {
            assert_eq!(parse_runtime_secs(raw), None, "{raw:?}");
        }
    }

    #[test]
    fn blank_optional_text_is_rejected_not_stored() {
        // Team 11: Some("") is neither a value nor "unknown"; in a
        // details merge it would shadow a richer copy's text.
        let mut item = MediaItem::new(
            MediaId::imdb("tt0133093").unwrap(),
            MediaKind::Movie,
            "The Matrix",
        );
        item.description = Some(String::new());
        assert!(item.validate().is_err());
        item.description = Some("  \n ".to_owned());
        assert!(item.validate().is_err());
        item.description = Some("A hacker learns the truth.".to_owned());
        assert!(item.validate().is_ok());
        item.description = None;
        assert!(item.validate().is_ok());

        let mut season = Season::new(item.id.clone(), 1);
        season.title = Some(" ".to_owned());
        assert!(season.validate().is_err());
        let mut episode = Episode::new(item.id, 1, 1, "Pilot");
        episode.description = Some(String::new());
        assert!(episode.validate().is_err());
    }

    #[test]
    fn episode_key_and_validation() {
        let ep = Episode::new(
            MediaId::imdb("tt0903747").unwrap(),
            1,
            2,
            "Cat's in the Bag...",
        );
        assert_eq!(ep.key(), "s01e02");
        assert!(ep.validate().is_ok());

        let bad = Episode::new(MediaId::imdb("tt0903747").unwrap(), 1, 0, "Nope");
        assert!(bad.validate().is_err());
    }
}
