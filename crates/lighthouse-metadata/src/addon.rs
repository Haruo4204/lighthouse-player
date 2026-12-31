//! Pure mapping functions from addon payloads (via `lighthouse-addon`) to
//! `lighthouse-core` types, used by [`crate::MetadataService`].
//!
//! This is deliberately generic: any addon declaring `catalog`/`meta`
//! resources can serve metadata. No particular third-party metadata
//! service is hardcoded or assumed.
//!
//! Addon payloads are untrusted and `lighthouse-core` validation is
//! strict (bounded, control/bidi-free text; bounded URLs and episode
//! numbering; real calendar air dates). Mapping therefore
//! sanitizes or drops individual bad fields — a hostile poster,
//! genre, description, or air date must not sink an otherwise good
//! item/episode. Only identity fields stay hard failures: an item
//! with no usable id, kind, or title, and an episode with no usable
//! numbering or title, cannot be represented honestly.

use std::borrow::Cow;

use lighthouse_addon::{MetaDetail, MetaLink, MetaPreview, Stream, Video};
use lighthouse_core::{parse_runtime_secs, Episode, MediaId, MediaItem, MediaKind};

// Field caps mirroring `lighthouse-core` validation (its `MAX_*_CHARS`
// constants are not re-exported). Sanitizing to the same bounds
// keeps `validate()` a backstop instead of the failure path.
const MAX_PROVIDER_CHARS: usize = 64;
const MAX_TITLE_CHARS: usize = 512;
const MAX_DESCRIPTION_CHARS: usize = 8_192;
const MAX_URL_CHARS: usize = 2_048;
const MAX_SEASON_NUMBER: u32 = 10_000;
const MAX_EPISODE_NUMBER: u32 = 100_000;

use crate::{MediaDetails, ProviderError};

/// Map an addon content type to a core kind. `tv` (linear channels in the
/// protocol) maps to [`MediaKind::Channel`]; unknown types return `None`.
pub fn media_kind_from_addon(kind: &str) -> Option<MediaKind> {
    match kind {
        "movie" => Some(MediaKind::Movie),
        "series" => Some(MediaKind::Series),
        "channel" | "tv" => Some(MediaKind::Channel),
        _ => None,
    }
}

/// Derive the [`MediaId`] provider namespace for an addon ID such as
/// `org.example.cinema` → `org-example-cinema` (core namespaces allow
/// lowercase alphanumerics, `-`, and `_`).
pub fn provider_namespace(addon_id: &str) -> String {
    let ns: String = addon_id
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    // Core caps provider namespaces; truncate (then re-trim a
    // dangling separator) instead of letting every item from a
    // long-id addon fail validation.
    let ns: String = ns
        .trim_matches('-')
        .chars()
        .take(MAX_PROVIDER_CHARS)
        .collect();
    let ns = ns.trim_end_matches('-');
    if ns.is_empty() {
        "addon".to_owned()
    } else {
        ns.to_owned()
    }
}

/// Build the core ID for an addon item. IMDb IDs (`tt…`) are recognized
/// across addons, so they share the `imdb` namespace and the same title
/// from two addons deduplicates; everything else is namespaced per addon.
pub fn media_id_for(addon_namespace: &str, addon_item_id: &str) -> Result<MediaId, ProviderError> {
    let provider: Cow<'_, str> = if addon_item_id.starts_with("tt")
        && addon_item_id[2..].chars().all(|c| c.is_ascii_digit())
        && addon_item_id.len() > 2
    {
        Cow::Borrowed("imdb")
    } else if !addon_namespace.is_empty()
        && addon_namespace.len() <= MAX_PROVIDER_CHARS
        && addon_namespace
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        // Already a valid core namespace (the service path derives
        // it via `provider_namespace`): borrow, no allocation.
        Cow::Borrowed(addon_namespace)
    } else {
        Cow::Owned(provider_namespace(addon_namespace))
    };
    // The external id itself is identity: never stripped/truncated
    // into a different (possibly colliding) id. A bad one fails
    // this item only.
    MediaId::new(provider.as_ref(), addon_item_id)
        .map_err(|e| ProviderError::InvalidResponse(e.to_string()))
}

/// First plausible 4-digit year in a `releaseInfo` string
/// (`"1994"`, `"2000-2014"`, `"2000-"` all yield their start year).
/// A window inside a longer digit run is not a year: `"12000"`
/// yields `None`, not an invented 2000.
pub fn parse_release_year(release_info: &str) -> Option<u16> {
    let bytes = release_info.as_bytes();
    bytes.windows(4).enumerate().find_map(|(i, w)| {
        let bounded = (i == 0 || !bytes[i - 1].is_ascii_digit())
            && (i + 4 == bytes.len() || !bytes[i + 4].is_ascii_digit());
        if bounded && w.iter().all(u8::is_ascii_digit) {
            let year: u16 = std::str::from_utf8(w).ok()?.parse().ok()?;
            (1888..=2100).contains(&year).then_some(year)
        } else {
            None
        }
    })
}

fn parse_rating(raw: &str) -> Option<f32> {
    raw.trim()
        .parse::<f32>()
        .ok()
        .filter(|r| r.is_finite() && (0.0..=10.0).contains(r))
        // Catalogs write 0 where nobody has voted.
        .filter(|r| *r > 0.0)
}

/// Keep only absolute http(s) artwork URLs; a bad poster from one addon
/// should not sink the whole item.
fn artwork(url: &Option<String>) -> Option<String> {
    url.as_ref().filter(|u| is_http_url(u)).cloned()
}

/// Cheap shape check only; full URL parsing and the egress gate
/// (private/loopback hosts, redirects) happen at fetch time in the
/// image cache / addon transport. Avoids a `Url::parse` allocation
/// per poster on the catalog hot path. Beyond core's shape rule,
/// drop over-cap URLs and credentialed ones: the fetch gate
/// refuses userinfo anyway, so keeping it would only persist a
/// dead URL with credentials at rest.
fn is_http_url(u: &str) -> bool {
    let rest = match u
        .strip_prefix("https://")
        .or_else(|| u.strip_prefix("http://"))
    {
        Some(rest) => rest,
        None => return false,
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !authority.is_empty()
        && !authority.contains('@')
        && u.chars().count() <= MAX_URL_CHARS
        && !u
            .chars()
            .any(|c| c.is_whitespace() || is_forbidden_text_char(c, false))
}

/// Characters core validation rejects in stored display text:
/// C0/C1 controls and DEL, plus bidi embedding/override controls
/// U+202A..=U+202E. Arabic, RLM/LRM, ALM and bidi isolates pass;
/// multi-line fields keep tab/newline/carriage-return.
fn is_forbidden_text_char(c: char, multiline: bool) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}')
        || (c.is_control() && !(multiline && matches!(c, '\t' | '\n' | '\r')))
}

/// Strip forbidden characters and cap at `max_chars`, trimming the
/// ends. Control characters become a space (they usually separate
/// words: `"a\tb"`, `"a\0b"`); bidi overrides vanish silently.
/// Clean, in-cap text keeps the no-allocation trim fast path.
fn sanitize_text(s: String, max_chars: usize, multiline: bool) -> String {
    let trimmed = s.trim();
    let mut count = 0;
    let clean = trimmed.chars().all(|c| {
        count += 1;
        count <= max_chars && !is_forbidden_text_char(c, multiline)
    });
    if clean {
        return trimmed_owned(s);
    }
    let mut out = String::with_capacity(trimmed.len().min(max_chars * 4));
    let mut kept = 0;
    for c in trimmed.chars() {
        if kept == max_chars {
            break;
        }
        if matches!(c, '\u{202a}'..='\u{202e}') {
            continue;
        }
        out.push(if is_forbidden_text_char(c, multiline) {
            ' '
        } else {
            c
        });
        kept += 1;
    }
    let end = out.trim_end().len();
    out.truncate(end);
    out
}

/// [`sanitize_text`] for an optional field: empty after sanitizing
/// drops the field, not the item/episode carrying it.
fn sanitize_optional(s: Option<String>, max_chars: usize, multiline: bool) -> Option<String> {
    s.map(|s| sanitize_text(s, max_chars, multiline))
        .filter(|s| !s.is_empty())
}

/// Move variant of [`artwork`]: no clone on the catalog hot path.
fn artwork_owned(url: Option<String>) -> Option<String> {
    url.filter(|u| is_http_url(u))
}

/// Trim without allocating when there is nothing to trim.
fn trimmed_owned(mut s: String) -> String {
    let trimmed = s.trim();
    if trimmed.len() == s.len() {
        s
    } else if trimmed.is_empty() {
        s.clear();
        s
    } else {
        trimmed.to_owned()
    }
}

/// Expand raw genre labels into normalized ones (D-6): a
/// comma/semicolon/pipe-joined label (`"Drama, Comedy"`, the string
/// form some addons send inside the array) splits into its parts,
/// control/bidi chars are stripped, and an over-long label
/// truncates to the genre cap instead of being dropped whole.
/// Placeholder removal, case-insensitive dedup, and the per-item
/// count cap stay in `discovery::normalize_genres`, whose cap
/// counts retained labels — a placeholder flood ahead of a real
/// genre cannot starve it here.
fn expand_genres<'a>(raw: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    crate::discovery::normalize_genres(
        raw.into_iter()
            .flat_map(|label| label.split([',', ';', '|']))
            .map(|part| {
                sanitize_text(
                    part.to_owned(),
                    crate::discovery::MAX_GENRE_LABEL_CHARS,
                    false,
                )
            })
            .filter(|g| !g.is_empty())
            .collect(),
    )
}

/// Pure mapping: catalog preview → core item.
pub fn preview_to_item(namespace: &str, preview: &MetaPreview) -> Result<MediaItem, ProviderError> {
    preview_into_item(namespace, preview.clone())
}

/// Move-based [`preview_to_item`]: consumes the preview so its strings
/// move into the item instead of cloning (catalog pages are the hot path).
pub fn preview_into_item(
    namespace: &str,
    preview: MetaPreview,
) -> Result<MediaItem, ProviderError> {
    // Title is identity-adjacent: sanitize it, but an item left
    // with no usable title at all is a hard error.
    let id = media_id_for(namespace, &preview.id);
    if let Ok(id) = &id {
        crate::known::note(&id.external_id, &preview);
    }
    let name = match &id {
        Ok(id) => crate::known::shown_title(&id.external_id, &preview.name),
        Err(_) => preview.name,
    };
    let title = sanitize_text(name, MAX_TITLE_CHARS, false);
    if title.is_empty() {
        return Err(ProviderError::InvalidResponse(
            "meta item with empty name".into(),
        ));
    }
    let kind = media_kind_from_addon(&preview.kind).ok_or_else(|| {
        // Truncated: never echo an unbounded hostile value.
        let kind: String = preview.kind.chars().take(64).collect();
        ProviderError::InvalidResponse(format!("unsupported content type `{kind}`"))
    })?;
    let year = preview.release_info.as_deref().and_then(parse_release_year);
    let rating = preview.imdb_rating.as_deref().and_then(parse_rating);
    let mut item = MediaItem::new(id?, kind, title);
    item.year = year;
    // Genre honesty: placeholders ("Unknown", "N/A", …) are not
    // genres; an item with no real genre data keeps an empty
    // list. See `expand_genres` for the accepted label forms.
    // `genres` plus legacy singular `genre` (M-5: TMDB sends both,
    // YouTube channels only the singular) — unioned, deduped.
    item.genres = expand_genres(
        preview
            .genres
            .iter()
            .chain(preview.genre.iter())
            .map(String::as_str),
    );
    item.poster_url = artwork_owned(preview.poster);
    item.backdrop_url = artwork_owned(preview.background);
    item.description = sanitize_optional(preview.description, MAX_DESCRIPTION_CHARS, true);
    item.rating = rating;
    if item.validate().is_err() {
        // Backstop: sanitizing above should already satisfy core,
        // but if a future core rule rejects an optional field,
        // drop the optionals rather than the whole item.
        item.genres.clear();
        item.poster_url = None;
        item.backdrop_url = None;
        item.description = None;
        item.year = None;
        item.rating = None;
        item.validate()
            .map_err(|e| ProviderError::InvalidResponse(e.to_string()))?;
    }
    Ok(item)
}

/// Pure mapping: one addon video → core episode. Season/episode come from
/// the explicit fields when present, else from the trailing
/// `:{season}:{episode}` of the video ID. Returns `None` when neither
/// yields an episode number (e.g. a movie's single video).
pub fn video_to_episode(series_id: &MediaId, video: &Video) -> Option<Episode> {
    let (season, episode) = match (video.season, video.episode) {
        (Some(s), Some(e)) => (s, e),
        _ => {
            let mut parts = video.id.rsplit(':');
            let episode: u32 = parts.next()?.parse().ok()?;
            let season: u32 = parts.next()?.parse().ok()?;
            (season, episode)
        }
    };
    // Numbering is identity: out-of-bounds values drop the episode
    // rather than being clamped into a different one.
    if season > MAX_SEASON_NUMBER || episode == 0 || episode > MAX_EPISODE_NUMBER {
        return None;
    }
    let title = sanitize_text(video.title.clone(), MAX_TITLE_CHARS, false);
    if title.is_empty() {
        return None;
    }
    let mut ep = Episode::new(series_id.clone(), season, episode, title);
    ep.description = sanitize_optional(video.overview.clone(), MAX_DESCRIPTION_CHARS, true);
    // A malformed/impossible air date drops the field, not the
    // episode (shape alone let `2024-99-99` through before).
    ep.air_date = video
        .released
        .as_ref()
        .and_then(|r| r.get(..10))
        .filter(|date| is_calendar_date(date))
        .map(str::to_owned);
    ep.thumbnail_url = artwork(&video.thumbnail);
    // Per-video runtime string (`"24 min"`, M-4); unparseable
    // drops the field, never guesses.
    ep.runtime_secs = video.runtime.as_deref().and_then(parse_runtime_secs);
    if ep.validate().is_err() {
        // Backstop, as in `preview_into_item`: drop optionals
        // before dropping the episode.
        ep.description = None;
        ep.air_date = None;
        ep.thumbnail_url = None;
        ep.runtime_secs = None;
        ep.validate().ok()?;
    }
    Some(ep)
}

/// Strict `YYYY-MM-DD` calendar date, year in core's 1888..=2100
/// window (mirrors `lighthouse-core` air-date validation).
fn is_calendar_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let mut parts = [0u32; 3];
    for (part, range) in [(0, 0..4), (1, 5..7), (2, 8..10)] {
        for &byte in &bytes[range] {
            if !byte.is_ascii_digit() {
                return false;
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
        _ => return false,
    };
    (1888..=2100).contains(&year) && day >= 1 && day <= days_in_month
}

/// Playback identity of one addon video (D-3), preserved alongside
/// [`MediaDetails`] because core `Episode` cannot hold it: the raw
/// video ID stream addons key on (never reconstruct
/// `{requested}:{season}:{episode}` when this exists), its
/// numbering when usable, `available`, release date, and exclusive
/// streams. A non-empty `exclusive_streams` means the serving
/// addon must not be bypassed: do not ask other addons for this
/// video, and offer these streams. Unnumbered videos (a movie's
/// single video, default-video series) and duplicate
/// `(season, episode)` copies under distinct IDs all keep a hint
/// even though they produce no (or one shared) `Episode` row.
#[allow(dead_code)] // D-3 API: pending lib.rs re-export + service/app wiring
#[derive(Debug, Clone, PartialEq)]
pub struct VideoPlaybackHint {
    /// Raw addon video ID, verbatim (validated, never rewritten).
    pub video_id: String,
    /// Sanitized video title; may be empty.
    pub title: String,
    /// Usable numbering, when the explicit fields or the ID tail
    /// yield an in-bounds `(season, episode)`; else both `None`.
    pub season_number: Option<u32>,
    pub episode_number: Option<u32>,
    /// Addon-declared availability; `None` means unknown, not
    /// available-by-default for labelling purposes.
    pub available: Option<bool>,
    /// Validated `YYYY-MM-DD` release date, when declared.
    pub released: Option<String>,
    /// Exclusive streams for this video (capped like the wire
    /// parser); empty means no exclusivity was declared.
    pub exclusive_streams: Vec<Stream>,
    /// Parsed per-video runtime, when declared parseably.
    pub runtime_secs: Option<u32>,
}

#[allow(dead_code)] // D-3 API: pending lib.rs re-export + service/app wiring
impl VideoPlaybackHint {
    /// Declared unavailable (`available: false`). Callers label
    /// such videos and skip them as Play/Next-Up targets; they are
    /// never hidden.
    pub fn is_unavailable(&self) -> bool {
        self.available == Some(false)
    }
}

/// Detail-level playback hints (D-3): `defaultVideoId` (the play
/// target when no numbered episodes exist — querying streams for
/// the meta ID instead is exactly what it exists to avoid),
/// live/scheduled flags, and one [`VideoPlaybackHint`] per usable
/// video, in payload order.
#[allow(dead_code)] // D-3 API: pending lib.rs re-export + service/app wiring
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DetailsPlaybackHints {
    pub default_video_id: Option<String>,
    pub is_live: bool,
    pub has_scheduled_videos: bool,
    pub videos: Vec<VideoPlaybackHint>,
}

#[allow(dead_code)] // D-3 API: pending lib.rs re-export + service/app wiring
impl DetailsPlaybackHints {
    /// Hint for an exact raw video ID.
    pub fn video(&self, video_id: &str) -> Option<&VideoPlaybackHint> {
        self.videos.iter().find(|v| v.video_id == video_id)
    }

    /// First hint carrying this numbering. Duplicate-number copies
    /// remain in `videos` under their distinct IDs.
    pub fn for_episode(&self, season: u32, episode: u32) -> Option<&VideoPlaybackHint> {
        self.videos
            .iter()
            .find(|v| v.season_number == Some(season) && v.episode_number == Some(episode))
    }

    /// The hint `defaultVideoId` points at, when that video was
    /// also listed. The ID itself is preserved either way.
    pub fn default_video(&self) -> Option<&VideoPlaybackHint> {
        self.video(self.default_video_id.as_deref()?)
    }

    /// Stream-query target for Play with no episode selected:
    /// `defaultVideoId` when declared, else the sole listed video,
    /// else `None` (numbered episodes are selected individually).
    pub fn play_target_id(&self) -> Option<&str> {
        if let Some(id) = &self.default_video_id {
            return Some(id);
        }
        match self.videos.as_slice() {
            [only] => Some(&only.video_id),
            _ => None,
        }
    }
}

/// Detail fields core `MediaItem` has no home for yet (M-4):
/// cast/director/writer names, item runtime, and logo artwork.
/// Carried on the detail result (sanitized, capped) instead of
/// being parsed-then-dropped; persistence/UI homes are a later
/// coordinated change, but nothing is discarded at this boundary.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DetailExtras {
    pub cast: Vec<String>,
    pub directors: Vec<String>,
    pub writers: Vec<String>,
    /// Parsed item runtime (`"2h16min"` -> 8160); `None` when
    /// absent or unparseable — never guessed.
    pub runtime_secs: Option<u32>,
    /// Logo artwork URL (http(s), uncredentialed, capped).
    pub logo_url: Option<String>,
    pub trailer_streams: Vec<Stream>,
}

impl DetailExtras {
    pub fn is_empty(&self) -> bool {
        self.cast.is_empty()
            && self.directors.is_empty()
            && self.writers.is_empty()
            && self.runtime_secs.is_none()
            && self.logo_url.is_none()
            && self.trailer_streams.is_empty()
    }
}

/// [`MediaDetails`] plus its [`DetailsPlaybackHints`] and
/// [`DetailExtras`]: the full detail mapping, with nothing
/// playback- or display-relevant discarded. The service carries
/// this through `DetailResult`; `detail_into_details` keeps its
/// old shape for callers that only need item/episodes.
#[derive(Debug, Clone, PartialEq)]
pub struct DetailedMediaDetails {
    pub details: MediaDetails,
    pub playback: DetailsPlaybackHints,
    pub extras: DetailExtras,
}

/// A raw video/default ID is identity: keep it verbatim or drop
/// the hint, never trim/truncate it into a different ID. Bounded
/// like core external IDs; whitespace/control/bidi disqualify.
fn usable_video_id(id: &str) -> Option<String> {
    let usable = !id.is_empty()
        && id.chars().count() <= MAX_TITLE_CHARS
        && !id
            .chars()
            .any(|c| c.is_whitespace() || is_forbidden_text_char(c, false));
    usable.then(|| id.to_owned())
}

/// Numbering exactly as [`video_to_episode`] derives it, exposed
/// only when in bounds (episode 0 / absurd numbers stay unnumbered
/// hints rather than invented episodes).
fn video_numbering(video: &Video) -> (Option<u32>, Option<u32>) {
    let numbering = match (video.season, video.episode) {
        (Some(s), Some(e)) => Some((s, e)),
        _ => {
            let mut parts = video.id.rsplit(':');
            match (parts.next(), parts.next()) {
                (Some(e), Some(s)) => match (s.parse::<u32>(), e.parse::<u32>()) {
                    (Ok(s), Ok(e)) => Some((s, e)),
                    _ => None,
                },
                _ => None,
            }
        }
    };
    match numbering {
        Some((s, e)) if s <= MAX_SEASON_NUMBER && (1..=MAX_EPISODE_NUMBER).contains(&e) => {
            (Some(s), Some(e))
        }
        _ => (None, None),
    }
}

fn video_hint(video: &Video) -> Option<VideoPlaybackHint> {
    let (season_number, episode_number) = video_numbering(video);
    Some(VideoPlaybackHint {
        video_id: usable_video_id(&video.id)?,
        title: sanitize_text(video.title.clone(), MAX_TITLE_CHARS, false),
        season_number,
        episode_number,
        available: video.available,
        released: video
            .released
            .as_ref()
            .and_then(|r| r.get(..10))
            .filter(|date| is_calendar_date(date))
            .map(str::to_owned),
        exclusive_streams: video
            .streams
            .iter()
            .take(lighthouse_addon::MAX_STREAMS)
            .cloned()
            .collect(),
        runtime_secs: video.runtime.as_deref().and_then(parse_runtime_secs),
    })
}

/// Fill `hint`'s unknown fields from `base` (same video ID): a
/// sparse re-fetch must not erase known availability, numbering,
/// release date, or exclusivity. Present values always win.
fn fill_hint_gaps(hint: &mut VideoPlaybackHint, base: &VideoPlaybackHint) {
    if hint.title.is_empty() {
        hint.title.clone_from(&base.title);
    }
    if hint.season_number.is_none() {
        hint.season_number = base.season_number;
        hint.episode_number = base.episode_number;
    }
    if hint.available.is_none() {
        hint.available = base.available;
    }
    if hint.released.is_none() {
        hint.released.clone_from(&base.released);
    }
    if hint.exclusive_streams.is_empty() {
        hint.exclusive_streams.clone_from(&base.exclusive_streams);
    }
    if hint.runtime_secs.is_none() {
        hint.runtime_secs = base.runtime_secs;
    }
}

const MAX_CAST: usize = 64;
const MAX_CREW: usize = 32;
const MAX_PERSON_CHARS: usize = 256;

/// Sanitized person names: control/bidi stripped, capped in
/// length and count, case-insensitively deduped (first spelling
/// wins), empties dropped. Order is the addon's (billing order).
fn sanitize_people(raw: &[String], cap: usize) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for name in raw {
        if out.len() >= cap {
            break;
        }
        let name = sanitize_text(name.clone(), MAX_PERSON_CHARS, false);
        if !name.is_empty() && seen.insert(name.to_lowercase()) {
            out.push(name);
        }
    }
    out
}

/// Union of detail-first then base-extra names, same rules as
/// [`sanitize_people`] (merge path: sparse detail cannot strip
/// known cast/crew, present detail billing order leads).
fn merge_people(detail: Vec<String>, base: &[String], cap: usize) -> Vec<String> {
    let mut seen: std::collections::HashSet<String> =
        detail.iter().map(|n| n.to_lowercase()).collect();
    let mut out = detail;
    for name in base {
        if out.len() >= cap {
            break;
        }
        let name = sanitize_text(name.clone(), MAX_PERSON_CHARS, false);
        if !name.is_empty() && seen.insert(name.to_lowercase()) {
            out.push(name);
        }
    }
    out.truncate(cap);
    out
}

/// Extract [`DetailExtras`] from a meta response (M-4).
pub fn detail_extras(detail: &MetaDetail) -> DetailExtras {
    DetailExtras {
        trailer_streams: detail.trailer_streams.iter().take(8).cloned().collect(),
        cast: sanitize_people(&detail.cast, MAX_CAST),
        directors: sanitize_people(&detail.director, MAX_CREW),
        writers: sanitize_people(&detail.writer, MAX_CREW),
        runtime_secs: detail.runtime.as_deref().and_then(parse_runtime_secs),
        logo_url: artwork(&detail.logo),
    }
}

/// [`merge_richer_item`] rules for [`DetailExtras`]: detail wins
/// where present, base fills gaps, name lists union.
pub fn merge_richer_extras(base: &DetailExtras, detail: DetailExtras) -> DetailExtras {
    DetailExtras {
        trailer_streams: if detail.trailer_streams.is_empty() {
            base.trailer_streams.clone()
        } else {
            detail.trailer_streams
        },
        cast: merge_people(detail.cast, &base.cast, MAX_CAST),
        directors: merge_people(detail.directors, &base.directors, MAX_CREW),
        writers: merge_people(detail.writers, &base.writers, MAX_CREW),
        runtime_secs: detail.runtime_secs.or(base.runtime_secs),
        logo_url: detail.logo_url.or_else(|| artwork(&base.logo_url)),
    }
}

/// Extract the playback hints a meta response declares (D-3).
/// Videos with unusable IDs drop their hint only; duplicate IDs
/// merge (first wins, gaps filled from later copies); duplicate
/// numbering under distinct IDs keeps every copy.
#[allow(dead_code)] // D-3 API: pending lib.rs re-export + service/app wiring
pub fn playback_hints(detail: &MetaDetail) -> DetailsPlaybackHints {
    let mut videos: Vec<VideoPlaybackHint> = Vec::new();
    let mut index_by_id: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for video in &detail.videos {
        let Some(hint) = video_hint(video) else {
            continue;
        };
        match index_by_id.get(&hint.video_id) {
            Some(&index) => fill_hint_gaps(&mut videos[index], &hint),
            None => {
                index_by_id.insert(hint.video_id.clone(), videos.len());
                videos.push(hint);
            }
        }
    }
    DetailsPlaybackHints {
        default_video_id: detail
            .behavior_hints
            .default_video_id
            .as_deref()
            .and_then(usable_video_id),
        is_live: detail.behavior_hints.is_live,
        has_scheduled_videos: detail.behavior_hints.has_scheduled_videos,
        videos,
    }
}

/// Field-wise merge of a detail item over a richer known copy of
/// the same title (catalog preview, stored library row, another
/// addon's copy) — D-1. An absent detail field means "unknown",
/// never "known absent": the detail wins where it carries a
/// value, `base` fills the gaps, and genres are the union
/// (detail first, then base extras, placeholder/dedup/cap rules
/// applied). Identity is the detail's; a kind mismatch is a
/// different item and merges nothing. Base values that would not
/// pass the mapping layer's own field rules (non-http artwork,
/// out-of-range year/rating) never fill a gap, and if the merged
/// item somehow fails core validation the unmerged detail is
/// returned rather than a broken item.
///
/// Callers must apply this before display *and* persistence: a
/// sparse meta response must not strip a richer preview/stored
/// row's poster, backdrop, description, year, rating, or genres.
pub fn merge_richer_item(base: &MediaItem, detail: MediaItem) -> MediaItem {
    if base.kind != detail.kind {
        return detail;
    }
    let unmerged = detail.clone();
    let mut merged = detail;
    if merged.year.is_none() {
        merged.year = base.year.filter(|y| (1888..=2100).contains(y));
    }
    if merged.rating.is_none() {
        merged.rating = base
            .rating
            .filter(|r| r.is_finite() && (0.0..=10.0).contains(r));
    }
    if merged.poster_url.is_none() {
        merged.poster_url = artwork(&base.poster_url);
    }
    if merged.backdrop_url.is_none() {
        merged.backdrop_url = artwork(&base.backdrop_url);
    }
    if merged.description.is_none() {
        merged.description =
            sanitize_optional(base.description.clone(), MAX_DESCRIPTION_CHARS, true);
    }
    merged.genres = expand_genres(
        merged
            .genres
            .iter()
            .map(String::as_str)
            .chain(base.genres.iter().map(String::as_str)),
    );
    if merged.validate().is_err() {
        return unmerged;
    }
    merged
}

/// [`merge_richer_item`] for full details, plus episodes (D-2): a
/// sparse detail episode inherits description, runtime, air date,
/// and thumbnail from the base copy of the same
/// `(season, episode)`, and base-only episodes are *kept* — a
/// sparse upstream response (or an offline/library base merged
/// under one) must not hide episode data already in hand. The
/// merged list is sorted by numbering. A kind mismatch merges
/// nothing. Trade-off, deliberately: this merge cannot shrink a
/// list whose episodes genuinely vanished upstream; deletion of
/// stored ghosts is persistence's job (D-8), not a reason to blank
/// a library series on a thin response.
pub fn merge_richer_details(base: &MediaDetails, detail: MediaDetails) -> MediaDetails {
    let MediaDetails { item, mut episodes } = detail;
    if base.item.kind == item.kind && !base.episodes.is_empty() {
        // Indexed once: a linear scan per episode is quadratic on
        // a 10,000-episode series.
        let rich_by_number: std::collections::HashMap<(u32, u32), &Episode> = base
            .episodes
            .iter()
            .map(|e| ((e.season_number, e.episode_number), e))
            .collect();
        for episode in &mut episodes {
            let Some(rich) = rich_by_number
                .get(&(episode.season_number, episode.episode_number))
                .copied()
            else {
                continue;
            };
            let unmerged = episode.clone();
            if episode.description.is_none() {
                episode.description =
                    sanitize_optional(rich.description.clone(), MAX_DESCRIPTION_CHARS, true);
            }
            if episode.runtime_secs.is_none() {
                episode.runtime_secs = rich.runtime_secs.filter(|r| *r > 0);
            }
            if episode.air_date.is_none() {
                episode.air_date = rich
                    .air_date
                    .as_deref()
                    .filter(|date| is_calendar_date(date))
                    .map(str::to_owned);
            }
            if episode.thumbnail_url.is_none() {
                episode.thumbnail_url = artwork(&rich.thumbnail_url);
            }
            if episode.validate().is_err() {
                *episode = unmerged;
            }
        }
        // Union membership (D-2): retain valid base-only episodes,
        // re-keyed to the detail item (alias identity stays the
        // detail/requested key, D-4).
        let present: std::collections::HashSet<(u32, u32)> = episodes
            .iter()
            .map(|e| (e.season_number, e.episode_number))
            .collect();
        for rich in &base.episodes {
            if present.contains(&(rich.season_number, rich.episode_number)) {
                continue;
            }
            let mut kept = rich.clone();
            kept.series_id = item.id.clone();
            if kept.validate().is_ok() {
                episodes.push(kept);
            }
        }
        episodes.sort_by_key(|e| (e.season_number, e.episode_number));
    }
    MediaDetails {
        item: merge_richer_item(&base.item, item),
        episodes,
    }
}

/// [`merge_richer_details`] plus playback hints (D-2/D-3): detail
/// hints win per raw video ID with gaps filled from the base copy,
/// base-only hints are retained, and `defaultVideoId` falls back
/// to the base when the sparse detail declares none — identity,
/// availability, and exclusivity are never discarded by a merge.
/// Live/scheduled flags OR together (the wire booleans cannot
/// distinguish "absent" from "false", so a known `true` is kept).
/// A kind mismatch returns the detail untouched.
#[allow(dead_code)] // D-3 API: pending lib.rs re-export + service/app wiring
pub fn merge_richer_detailed_details(
    base: &DetailedMediaDetails,
    detail: DetailedMediaDetails,
) -> DetailedMediaDetails {
    if base.details.item.kind != detail.details.item.kind {
        return detail;
    }
    let DetailedMediaDetails {
        details,
        mut playback,
        extras,
    } = detail;
    let base_by_id: std::collections::HashMap<&str, &VideoPlaybackHint> = base
        .playback
        .videos
        .iter()
        .map(|v| (v.video_id.as_str(), v))
        .collect();
    let mut present: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(playback.videos.len());
    for hint in &mut playback.videos {
        if let Some(rich) = base_by_id.get(hint.video_id.as_str()) {
            fill_hint_gaps(hint, rich);
        }
        present.insert(hint.video_id.clone());
    }
    for rich in &base.playback.videos {
        if !present.contains(&rich.video_id) {
            playback.videos.push(rich.clone());
        }
    }
    if playback.default_video_id.is_none() {
        playback.default_video_id = base
            .playback
            .default_video_id
            .as_deref()
            .and_then(usable_video_id);
    }
    playback.is_live |= base.playback.is_live;
    playback.has_scheduled_videos |= base.playback.has_scheduled_videos;
    DetailedMediaDetails {
        details: merge_richer_details(&base.details, details),
        playback,
        extras: merge_richer_extras(&base.extras, extras),
    }
}

/// Year from a detail `released` timestamp, used only when
/// `releaseInfo` gave none. A full date must be a real calendar
/// date; a bare year must be bounded like `releaseInfo` years.
/// Anything else invents nothing.
fn released_year(released: &str) -> Option<u16> {
    let released = released.trim();
    if let Some(date) = released.get(..10) {
        if is_calendar_date(date) {
            return date.get(..4)?.parse().ok();
        }
        // Date-shaped but impossible (e.g. `2001-99-99`): no year.
        if date.as_bytes().get(4) == Some(&b'-') {
            return None;
        }
    }
    parse_release_year(released)
}

/// Shared tail of the detail mappings: episodes sorted/deduped,
/// then the preview-shaped item enriched — via the same merge a
/// sparse detail gets against a richer base — with the fields
/// `MetaDetail::preview()` drops that core can hold: year from
/// `released` and genres carried only as `links`
/// (`category: "genre"`, unioned after the detail's own genres).
fn finish_details(
    item: MediaItem,
    released: Option<&str>,
    links: &[MetaLink],
    videos: &[Video],
) -> MediaDetails {
    let mut episodes: Vec<Episode> = videos
        .iter()
        .filter_map(|v| video_to_episode(&item.id, v))
        .collect();
    episodes.sort_by_key(|e| (e.season_number, e.episode_number));
    episodes.dedup_by_key(|e| (e.season_number, e.episode_number));
    let mut enrichment = MediaItem::new(item.id.clone(), item.kind, item.title.clone());
    enrichment.year = released.and_then(released_year);
    enrichment.genres = links
        .iter()
        .filter(|link| link.category.eq_ignore_ascii_case("genre"))
        .map(|link| link.name.clone())
        .collect();
    merge_richer_details(
        &MediaDetails {
            item: enrichment,
            episodes: Vec::new(),
        },
        MediaDetails { item, episodes },
    )
}

/// Pure mapping: full meta → core details (item + episodes, sorted by
/// season/episode).
pub fn detail_to_details(
    namespace: &str,
    detail: &MetaDetail,
) -> Result<MediaDetails, ProviderError> {
    let item = preview_to_item(namespace, &detail.preview())?;
    Ok(finish_details(
        item,
        detail.released.as_deref(),
        &detail.links,
        &detail.videos,
    ))
}

/// Move-based [`detail_to_details`] for the service path, where the
/// response is owned. Episodes still go through [`video_to_episode`].
pub fn detail_into_details(
    namespace: &str,
    detail: MetaDetail,
) -> Result<MediaDetails, ProviderError> {
    let item = preview_into_item(namespace, detail.preview())?;
    Ok(finish_details(
        item,
        detail.released.as_deref(),
        &detail.links,
        &detail.videos,
    ))
}

/// [`detail_to_details`] with playback hints preserved (D-3).
#[allow(dead_code)] // D-3 API: pending lib.rs re-export + service/app wiring
pub fn detail_to_detailed_details(
    namespace: &str,
    detail: &MetaDetail,
) -> Result<DetailedMediaDetails, ProviderError> {
    Ok(DetailedMediaDetails {
        details: detail_to_details(namespace, detail)?,
        playback: playback_hints(detail),
        extras: detail_extras(detail),
    })
}

/// Move-based [`detail_to_detailed_details`] for the service path.
#[allow(dead_code)] // D-3 API: pending lib.rs re-export + service/app wiring
pub fn detail_into_detailed_details(
    namespace: &str,
    detail: MetaDetail,
) -> Result<DetailedMediaDetails, ProviderError> {
    let playback = playback_hints(&detail);
    let extras = detail_extras(&detail);
    Ok(DetailedMediaDetails {
        details: detail_into_details(namespace, detail)?,
        playback,
        extras,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview(json: &str) -> MetaPreview {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn maps_preview_to_item() {
        let item = preview_to_item(
            "org-example",
            &preview(
                r#"{"id":"tt0133093","type":"movie","name":"The Matrix",
                    "poster":"https://example.org/p.jpg",
                    "background":"https://example.org/b.jpg",
                    "description":"A hacker learns the truth.",
                    "releaseInfo":"1999","imdbRating":"8.7",
                    "genres":["Sci-Fi","Action"]}"#,
            ),
        )
        .unwrap();
        assert_eq!(item.id.to_string(), "imdb:tt0133093");
        assert_eq!(item.kind, MediaKind::Movie);
        assert_eq!(item.year, Some(1999));
        assert_eq!(item.rating, Some(8.7));
        assert_eq!(item.genres, vec!["Sci-Fi", "Action"]);
        assert_eq!(
            item.poster_url.as_deref(),
            Some("https://example.org/p.jpg")
        );
    }

    #[test]
    fn mapping_tolerates_dirty_fields() {
        let item = preview_to_item(
            "org-example",
            &preview(
                r#"{"id":"custom:42","type":"tv","name":" News ",
                    "poster":"file:///etc/passwd","releaseInfo":"2000-2014",
                    "imdbRating":"not-a-number"}"#,
            ),
        )
        .unwrap();
        assert_eq!(item.id.to_string(), "org-example:custom:42");
        assert_eq!(item.kind, MediaKind::Channel);
        assert_eq!(item.title, "News");
        assert_eq!(item.poster_url, None, "non-http artwork is dropped");
        assert_eq!(item.year, Some(2000));
        assert_eq!(item.rating, None);

        // Unknown type and empty name are hard errors.
        assert!(preview_to_item("ns", &preview(r#"{"id":"x","type":"book","name":"B"}"#)).is_err());
        assert!(
            preview_to_item("ns", &preview(r#"{"id":"x","type":"movie","name":"  "}"#)).is_err()
        );
    }

    #[test]
    fn mapping_sanitizes_hostile_fields() {
        // One bad optional field must not sink the item: control/
        // bidi chars are stripped, over-cap text truncated,
        // credentialed/over-cap artwork and hostile genres dropped.
        let long_title = "T".repeat(MAX_TITLE_CHARS + 100);
        let long_desc = "d".repeat(MAX_DESCRIPTION_CHARS + 100);
        let long_poster = format!("https://example.org/{}.jpg", "p".repeat(MAX_URL_CHARS));
        let item = preview_into_item(
            "org-example",
            MetaPreview {
                id: "tt0000001".into(),
                kind: "movie".into(),
                name: format!("  فيلم\u{0}evil\u{202e} {long_title}"),
                poster: Some("https://user:pass@example.org/p.jpg".into()),
                background: Some(long_poster),
                description: Some(format!("line\n\u{7}{long_desc}")),
                release_info: Some("12000".into()),
                imdb_rating: Some("8.7".into()),
                genres: vec!["دراما".into(), "\u{202e}".into(), "دراما".into()],
                genre: Vec::new(),
                poster_shape: None,
                logo: None,
                ..MetaPreview::default()
            },
        )
        .unwrap();
        assert!(item.title.starts_with("فيلم evil "));
        assert_eq!(item.title.chars().count(), MAX_TITLE_CHARS);
        assert!(!item.title.chars().any(char::is_control));
        assert_eq!(item.poster_url, None, "credentialed artwork dropped");
        assert_eq!(item.backdrop_url, None, "over-cap artwork dropped");
        let desc = item.description.as_ref().unwrap();
        assert!(desc.starts_with("line\n "));
        assert_eq!(desc.chars().count(), MAX_DESCRIPTION_CHARS);
        assert_eq!(item.year, None, "no year invented from a digit run");
        assert_eq!(item.genres, vec!["دراما"]);
        item.validate().unwrap();

        // Identity failures stay hard errors.
        assert!(preview_to_item(
            "ns",
            &preview(r#"{"id":"x","type":"movie","name":"\u0000\u202e"}"#)
        )
        .is_err());
        assert!(preview_to_item(
            "ns",
            &preview(&format!(
                r#"{{"id":"{}","type":"movie","name":"B"}}"#,
                "x".repeat(513)
            ))
        )
        .is_err());
        // Long addon ids truncate to a valid namespace.
        assert_eq!(
            provider_namespace(&"a".repeat(100)).len(),
            MAX_PROVIDER_CHARS
        );
    }

    #[test]
    fn episode_mapping_drops_bad_fields_not_episode() {
        let detail: MetaDetail = serde_json::from_str(
            r#"{"id":"tt1","type":"series","name":"S","videos":[
                {"id":"tt1:1:1","title":"First\u0000Ep","season":1,"episode":1,
                 "released":"2024-99-99T00:00:00Z",
                 "thumbnail":"https://user:pass@example.org/t.jpg",
                 "overview":"ok\u0007"},
                {"id":"tt1:1:2","title":"Leap","season":1,"episode":2,
                 "released":"2023-02-29T00:00:00Z"},
                {"id":"tt1:10001:1","title":"Too far","season":10001,"episode":1},
                {"id":"tt1:1:100001","title":"Too many","season":1,"episode":100001},
                {"id":"tt1:1:3","title":"\u0000","season":1,"episode":3}
            ]}"#,
        )
        .unwrap();
        let details = detail_to_details("ns", &detail).unwrap();
        assert_eq!(details.episodes.len(), 2);
        assert_eq!(details.episodes[0].title, "First Ep");
        assert_eq!(details.episodes[0].air_date, None);
        assert_eq!(details.episodes[0].thumbnail_url, None);
        assert_eq!(details.episodes[0].description.as_deref(), Some("ok"));
        assert_eq!(
            details.episodes[1].air_date, None,
            "2023 is not a leap year"
        );
    }

    #[test]
    fn maps_detail_with_episodes() {
        let detail: MetaDetail = serde_json::from_str(
            r#"{"id":"tt0108778","type":"series","name":"Example Show",
                "releaseInfo":"1994-2004","imdbRating":8.9,
                "videos":[
                    {"id":"tt0108778:1:2","title":"Second"},
                    {"id":"tt0108778:1:1","title":"Pilot","season":1,"episode":1,
                     "released":"1994-09-22T00:00:00.000Z",
                     "thumbnail":"https://example.org/t.jpg","overview":"It begins."},
                    {"id":"tt0108778","title":"Not an episode"}
                ]}"#,
        )
        .unwrap();
        let details = detail_to_details("org-example", &detail).unwrap();
        assert_eq!(details.item.year, Some(1994));
        assert_eq!(details.item.rating, Some(8.9));
        assert_eq!(details.episodes.len(), 2, "movie-style video is skipped");
        // Sorted, with season/episode recovered from the ID when absent.
        assert_eq!(details.episodes[0].title, "Pilot");
        assert_eq!(details.episodes[0].air_date.as_deref(), Some("1994-09-22"));
        assert_eq!(details.episodes[1].key(), "s01e02");
    }

    #[test]
    fn namespace_and_year_parsing() {
        assert_eq!(
            provider_namespace("org.example.Cinema"),
            "org-example-cinema"
        );
        assert_eq!(provider_namespace("..."), "addon");
        assert_eq!(parse_release_year("2000-"), Some(2000));
        assert_eq!(parse_release_year(""), None);
        assert_eq!(parse_release_year("year unknown"), None);
    }

    fn rich_item() -> MediaItem {
        let mut item = MediaItem::new(
            media_id_for("org-example", "tt0000001").unwrap(),
            MediaKind::Movie,
            "Rich Title",
        );
        item.year = Some(2001);
        item.genres = vec!["Drama".into(), "Sci-Fi".into()];
        item.poster_url = Some("https://example.org/p.jpg".into());
        item.backdrop_url = Some("https://example.org/b.jpg".into());
        item.description = Some("Rich synopsis.".into());
        item.rating = Some(9.1);
        item
    }

    #[test]
    fn sparse_detail_merge_keeps_richer_base_fields() {
        // D-1 probe: rich preview/stored row vs sparse detail
        // (name only) — no known field may be erased.
        let base = rich_item();
        let sparse = MediaItem::new(base.id.clone(), MediaKind::Movie, "Sparse Title");
        let merged = merge_richer_item(&base, sparse);
        assert_eq!(merged.title, "Sparse Title", "detail title wins");
        assert_eq!(merged.year, Some(2001));
        assert_eq!(merged.genres, ["Drama", "Sci-Fi"]);
        assert_eq!(
            merged.poster_url.as_deref(),
            Some("https://example.org/p.jpg")
        );
        assert_eq!(
            merged.backdrop_url.as_deref(),
            Some("https://example.org/b.jpg")
        );
        assert_eq!(merged.description.as_deref(), Some("Rich synopsis."));
        assert_eq!(merged.rating, Some(9.1));
        merged.validate().unwrap();
    }

    #[test]
    fn detail_fields_win_and_genres_union() {
        let base = rich_item();
        let mut detail = MediaItem::new(base.id.clone(), MediaKind::Movie, "Detail Title");
        detail.year = Some(2002);
        detail.genres = vec!["drama".into(), "Comedy".into(), "Unknown".into()];
        detail.poster_url = Some("https://example.org/new.jpg".into());
        detail.rating = Some(7.5);
        let merged = merge_richer_item(&base, detail);
        assert_eq!(merged.year, Some(2002), "present detail year wins");
        assert_eq!(merged.rating, Some(7.5));
        assert_eq!(
            merged.poster_url.as_deref(),
            Some("https://example.org/new.jpg")
        );
        assert_eq!(
            merged.backdrop_url.as_deref(),
            Some("https://example.org/b.jpg"),
            "absent detail backdrop filled from base"
        );
        // Union: detail first (its casing), base extras appended,
        // case-duplicates and placeholders dropped.
        assert_eq!(merged.genres, ["drama", "Comedy", "Sci-Fi"]);

        // Kind mismatch is a different item: never merge across it.
        let other_kind = MediaItem::new(base.id.clone(), MediaKind::Series, "Other");
        let merged = merge_richer_item(&base, other_kind);
        assert_eq!(merged.year, None);
        assert!(merged.genres.is_empty());
    }

    #[test]
    fn detail_preserves_default_video_exclusive_stream_and_availability() {
        // D-3 probe: a movie whose only video is unnumbered, with
        // `defaultVideoId`, `available: false`, and an exclusive
        // stream. Episodes stay empty, but none of the playback
        // identity may be discarded.
        let detail: MetaDetail = serde_json::from_str(
            r#"{"id":"custom-9","type":"movie","name":"M",
                "behaviorHints":{"defaultVideoId":"custom-video-9","isLive":true},
                "videos":[{"id":"custom-video-9","title":"Main",
                    "available":false,
                    "streams":[{"url":"https://example.org/exclusive.mp4",
                                 "name":"Exclusive"}]}]}"#,
        )
        .unwrap();
        let detailed = detail_to_detailed_details("org-example", &detail).unwrap();
        assert!(detailed.details.episodes.is_empty());
        assert_eq!(
            detailed.playback.default_video_id.as_deref(),
            Some("custom-video-9")
        );
        assert!(detailed.playback.is_live);
        assert_eq!(detailed.playback.play_target_id(), Some("custom-video-9"));
        let hint = detailed.playback.default_video().unwrap();
        assert_eq!(hint.video_id, "custom-video-9");
        assert_eq!(hint.available, Some(false));
        assert!(hint.is_unavailable());
        assert_eq!(hint.season_number, None);
        assert_eq!(hint.exclusive_streams.len(), 1);
        assert_eq!(
            hint.exclusive_streams[0].url.as_deref(),
            Some("https://example.org/exclusive.mp4")
        );
    }

    #[test]
    fn detail_preserves_raw_video_ids_for_duplicates_and_future_episodes() {
        // Raw IDs are what stream addons key on (D-3/D-4): an
        // explicit S1E3 whose ID says `tmdb:603:2:7`, a duplicate
        // S1E3 under a distinct ID, and an unavailable future
        // episode all keep their identity in the hints even though
        // `Episode` can hold only one S1E3 row.
        let detail: MetaDetail = serde_json::from_str(
            r#"{"id":"tt0000001","type":"series","name":"S","videos":[
                {"id":"tmdb:603:2:7","title":"Third","season":1,"episode":3},
                {"id":"alt-cut-3","title":"Third (alt)","season":1,"episode":3},
                {"id":"tt0000001:1:4","title":"Future","season":1,"episode":4,
                 "available":false,"released":"2099-01-01T00:00:00Z"}
            ]}"#,
        )
        .unwrap();
        let detailed = detail_into_detailed_details("org-example", detail).unwrap();
        assert_eq!(detailed.details.episodes.len(), 2);
        assert_eq!(detailed.playback.videos.len(), 3);
        assert_eq!(
            detailed.playback.for_episode(1, 3).unwrap().video_id,
            "tmdb:603:2:7",
            "raw ID, never a reconstructed requested-id:number"
        );
        assert!(detailed.playback.video("alt-cut-3").is_some());
        let future = detailed.playback.for_episode(1, 4).unwrap();
        assert!(future.is_unavailable());
        assert_eq!(future.released.as_deref(), Some("2099-01-01"));
    }

    #[test]
    fn sparse_upstream_merge_keeps_library_episodes_and_playback_hints() {
        // D-2/D-3: offline/library data must not be hidden by a
        // sparse upstream response — episodes, the default video,
        // availability, and exclusive streams survive the merge.
        let detail: MetaDetail = serde_json::from_str(
            r#"{"id":"tt0000001","type":"series","name":"S",
                "behaviorHints":{"defaultVideoId":"tt0000001:1:1"},
                "videos":[
                    {"id":"tt0000001:1:1","title":"Pilot","season":1,"episode":1,
                     "available":false,
                     "streams":[{"url":"https://example.org/only.mp4"}]},
                    {"id":"tt0000001:1:2","title":"Second","season":1,"episode":2}
                ]}"#,
        )
        .unwrap();
        let base = detail_to_detailed_details("org-example", &detail).unwrap();
        // Sparse re-fetch: same title, one bare video, no hints.
        let sparse: MetaDetail = serde_json::from_str(
            r#"{"id":"tt0000001","type":"series","name":"S","videos":[
                {"id":"tt0000001:1:1","title":"Pilot","season":1,"episode":1}
            ]}"#,
        )
        .unwrap();
        let sparse = detail_to_detailed_details("org-example", &sparse).unwrap();
        let merged = merge_richer_detailed_details(&base, sparse);
        assert_eq!(
            merged.details.episodes.len(),
            2,
            "library episode S1E2 not hidden by sparse upstream"
        );
        assert_eq!(
            merged.playback.default_video_id.as_deref(),
            Some("tt0000001:1:1")
        );
        let pilot = merged.playback.for_episode(1, 1).unwrap();
        assert_eq!(pilot.available, Some(false), "known availability kept");
        assert_eq!(pilot.exclusive_streams.len(), 1, "exclusivity kept");
        assert!(merged.playback.video("tt0000001:1:2").is_some());

        // Present detail values still win over the base copy.
        let fresh: MetaDetail = serde_json::from_str(
            r#"{"id":"tt0000001","type":"series","name":"S",
                "behaviorHints":{"defaultVideoId":"tt0000001:1:2"},
                "videos":[{"id":"tt0000001:1:1","title":"Pilot","season":1,
                    "episode":1,"available":true,
                    "streams":[{"url":"https://example.org/new.mp4"}]}]}"#,
        )
        .unwrap();
        let fresh = detail_to_detailed_details("org-example", &fresh).unwrap();
        let merged = merge_richer_detailed_details(&base, fresh);
        assert_eq!(
            merged.playback.default_video_id.as_deref(),
            Some("tt0000001:1:2")
        );
        let pilot = merged.playback.for_episode(1, 1).unwrap();
        assert_eq!(pilot.available, Some(true));
        assert_eq!(
            pilot.exclusive_streams[0].url.as_deref(),
            Some("https://example.org/new.mp4")
        );
    }

    #[test]
    fn hostile_video_ids_drop_hint_not_detail() {
        let detail: MetaDetail = serde_json::from_str(
            r#"{"id":"tt0000001","type":"movie","name":"M",
                "behaviorHints":{"defaultVideoId":"bad id with spaces"},
                "videos":[
                    {"id":"","title":"Empty"},
                    {"id":"ok-video","title":"Fine"}
                ]}"#,
        )
        .unwrap();
        let detailed = detail_to_detailed_details("org-example", &detail).unwrap();
        assert_eq!(detailed.playback.default_video_id, None);
        assert_eq!(detailed.playback.videos.len(), 1);
        assert_eq!(detailed.playback.videos[0].video_id, "ok-video");
        // No default declared, one video: it is the play target.
        assert_eq!(detailed.playback.play_target_id(), Some("ok-video"));
    }

    #[test]
    fn merge_details_fills_episode_fields_and_keeps_library_episodes() {
        let base_item = rich_item();
        let mut rich_ep = Episode::new(base_item.id.clone(), 1, 1, "Pilot");
        rich_ep.description = Some("Rich overview.".into());
        rich_ep.runtime_secs = Some(2_700);
        rich_ep.air_date = Some("2001-01-01".into());
        rich_ep.thumbnail_url = Some("https://example.org/t.jpg".into());
        let mut vanished = Episode::new(base_item.id.clone(), 1, 2, "Vanished");
        vanished.description = Some("Gone upstream.".into());
        let base = MediaDetails {
            item: base_item.clone(),
            episodes: vec![rich_ep, vanished],
        };
        let detail = MediaDetails {
            item: MediaItem::new(base_item.id.clone(), MediaKind::Movie, "Sparse"),
            episodes: vec![Episode::new(base_item.id.clone(), 1, 1, "Pilot (detail)")],
        };
        let merged = merge_richer_details(&base, detail);
        assert_eq!(merged.item.year, Some(2001));
        assert_eq!(
            merged.episodes.len(),
            2,
            "D-2: a sparse upstream detail must not hide the \
             library/offline episode the base copy already holds"
        );
        assert_eq!(merged.episodes[1].title, "Vanished");
        assert_eq!(
            merged.episodes[1].description.as_deref(),
            Some("Gone upstream.")
        );
        let ep = &merged.episodes[0];
        assert_eq!(ep.title, "Pilot (detail)");
        assert_eq!(ep.description.as_deref(), Some("Rich overview."));
        assert_eq!(ep.runtime_secs, Some(2_700));
        assert_eq!(ep.air_date.as_deref(), Some("2001-01-01"));
        assert_eq!(
            ep.thumbnail_url.as_deref(),
            Some("https://example.org/t.jpg")
        );
    }

    #[test]
    fn detail_genres_from_links_and_year_from_released() {
        // D-6/D-5 slice: genres only via `links`, year only via
        // `released` — both were dropped by preview().
        let detail: MetaDetail = serde_json::from_str(
            r#"{"id":"tt0000001","type":"movie","name":"M",
                "released":"2001-02-03T00:00:00.000Z",
                "genres":["Drama"],
                "links":[
                    {"name":"Comedy","category":"genre","url":"https://example.org/g/comedy"},
                    {"name":"drama","category":"Genre","url":"https://example.org/g/drama"},
                    {"name":"A One","category":"cast","url":"https://example.org/c/a"}
                ]}"#,
        )
        .unwrap();
        let details = detail_into_details("org-example", detail).unwrap();
        assert_eq!(details.item.year, Some(2001));
        assert_eq!(details.item.genres, ["Drama", "Comedy"]);

        // releaseInfo, when present, still wins over `released`.
        let detail: MetaDetail = serde_json::from_str(
            r#"{"id":"tt0000001","type":"movie","name":"M",
                "releaseInfo":"1999","released":"2001-02-03"}"#,
        )
        .unwrap();
        assert_eq!(
            detail_to_details("org-example", &detail).unwrap().item.year,
            Some(1999)
        );
        // A malformed released date invents no year.
        let detail: MetaDetail = serde_json::from_str(
            r#"{"id":"tt0000001","type":"movie","name":"M",
                "released":"2001-99-99T00:00:00Z"}"#,
        )
        .unwrap();
        assert_eq!(
            detail_to_details("org-example", &detail).unwrap().item.year,
            None
        );
    }

    #[test]
    fn genre_forms_split_truncate_and_survive_placeholder_flood() {
        // Comma-joined label (string form inside the array) splits.
        let item = preview_to_item(
            "org-example",
            &preview(
                r#"{"id":"tt0000001","type":"movie","name":"M",
                    "genres":["Drama, Comedy; Thriller"]}"#,
            ),
        )
        .unwrap();
        assert_eq!(item.genres, ["Drama", "Comedy", "Thriller"]);

        // Over-long label truncates to the genre cap instead of
        // being dropped whole (65-char probe).
        let long = "G".repeat(65);
        let item = preview_to_item(
            "org-example",
            &preview(&format!(
                r#"{{"id":"tt0000001","type":"movie","name":"M","genres":["{long}"]}}"#
            )),
        )
        .unwrap();
        assert_eq!(item.genres.len(), 1);
        assert_eq!(
            item.genres[0].chars().count(),
            crate::discovery::MAX_GENRE_LABEL_CHARS
        );

        // Placeholder flood already in the vec must not starve a
        // real genre behind it (retained-count cap, not examined).
        let mut genres = vec!["Unknown".to_owned(); 3_000];
        genres.push("Drama".into());
        let item = preview_into_item(
            "org-example",
            MetaPreview {
                id: "tt0000001".into(),
                kind: "movie".into(),
                name: "M".into(),
                poster: None,
                poster_shape: None,
                background: None,
                logo: None,
                description: None,
                release_info: None,
                imdb_rating: None,
                genres,
                genre: Vec::new(),
                ..MetaPreview::default()
            },
        )
        .unwrap();
        assert_eq!(item.genres, ["Drama"]);
    }

    #[test]
    fn tmdb_shaped_meta_preserves_default_video_extras_and_genre_singular() {
        // Team-11 live shape (M-1/M-4/M-5): meta ID `tmdb:603`,
        // no videos, `defaultVideoId` is the IMDb ID streams key
        // on, runtime is a human string, `genre` singular rides
        // alongside `genres`, director/writer arrays, no cast.
        let detail: MetaDetail = serde_json::from_str(
            r#"{"id":"tmdb:603","type":"movie","name":"The Matrix",
                "releaseInfo":"1999","released":"1999-03-31T00:00:00.000Z",
                "runtime":"2h16min","imdbRating":"8.7",
                "genres":["Science Fiction"],"genre":["Action","science fiction"],
                "director":["Lana Wachowski","Lilly Wachowski"],
                "writer":["Lana Wachowski"],
                "logo":"https://example.org/logo.png",
                "poster":"https://example.org/p.jpg",
                "behaviorHints":{"defaultVideoId":"tt0133093"}}"#,
        )
        .unwrap();
        let detailed = detail_into_detailed_details("tmdb-addon", detail).unwrap();
        assert_eq!(detailed.details.item.id.to_string(), "tmdb-addon:tmdb:603");
        assert_eq!(
            detailed.playback.default_video_id.as_deref(),
            Some("tt0133093")
        );
        assert_eq!(detailed.playback.play_target_id(), Some("tt0133093"));
        assert!(detailed.details.episodes.is_empty());
        assert_eq!(detailed.details.item.genres, ["Science Fiction", "Action"]);
        assert_eq!(detailed.extras.runtime_secs, Some(8_160));
        assert_eq!(
            detailed.extras.directors,
            ["Lana Wachowski", "Lilly Wachowski"]
        );
        assert_eq!(detailed.extras.writers, ["Lana Wachowski"]);
        assert!(detailed.extras.cast.is_empty());
        assert_eq!(
            detailed.extras.logo_url.as_deref(),
            Some("https://example.org/logo.png")
        );
    }

    #[test]
    fn genre_singular_string_form_and_extras_sanitize_and_merge() {
        // YouTube-channel shape: only singular `genre`, as a bare
        // string. Hostile extras drop/sanitize, never sink detail.
        let detail: MetaDetail = serde_json::from_str(
            r#"{"id":"yt_id:chan","type":"channel","name":"Chan",
                "genre":"Animation",
                "cast":[" Keanu Reeves ","keanu reeves","","Bad\u0000Name"],
                "director":"Solo Director","runtime":"not a runtime",
                "logo":"https://user:pass@example.org/logo.png"}"#,
        )
        .unwrap();
        let detailed = detail_to_detailed_details("org-example", &detail).unwrap();
        assert_eq!(detailed.details.item.genres, ["Animation"]);
        assert_eq!(detailed.extras.cast, ["Keanu Reeves", "Bad Name"]);
        assert_eq!(detailed.extras.directors, ["Solo Director"]);
        assert_eq!(detailed.extras.runtime_secs, None, "never guessed");
        assert_eq!(detailed.extras.logo_url, None, "credentialed logo dropped");

        // Sparse re-fetch merged over the rich copy keeps extras;
        // present detail values lead.
        let sparse: MetaDetail = serde_json::from_str(
            r#"{"id":"yt_id:chan","type":"channel","name":"Chan",
                "cast":["New Actor"],"runtime":"24 min"}"#,
        )
        .unwrap();
        let sparse = detail_to_detailed_details("org-example", &sparse).unwrap();
        let merged = merge_richer_detailed_details(&detailed, sparse);
        assert_eq!(
            merged.extras.cast,
            ["New Actor", "Keanu Reeves", "Bad Name"]
        );
        assert_eq!(merged.extras.directors, ["Solo Director"]);
        assert_eq!(merged.extras.runtime_secs, Some(1_440));
        assert_eq!(merged.details.item.genres, ["Animation"]);
    }

    #[test]
    fn per_video_runtime_maps_to_episode_and_hint() {
        // Kitsu shape: runtime on item and per video.
        let detail: MetaDetail = serde_json::from_str(
            r#"{"id":"kitsu:7442","type":"series","name":"S","runtime":"24 min",
                "videos":[{"id":"kitsu:7442:1","title":"One","season":1,
                    "episode":1,"runtime":"24 min"},
                   {"id":"kitsu:7442:2","title":"Two","season":1,
                    "episode":2,"runtime":"bogus"}]}"#,
        )
        .unwrap();
        let detailed = detail_into_detailed_details("org-example", detail).unwrap();
        assert_eq!(detailed.extras.runtime_secs, Some(1_440));
        assert_eq!(detailed.details.episodes[0].runtime_secs, Some(1_440));
        assert_eq!(detailed.details.episodes[1].runtime_secs, None);
        assert_eq!(
            detailed.playback.for_episode(1, 1).unwrap().runtime_secs,
            Some(1_440)
        );
    }
}
