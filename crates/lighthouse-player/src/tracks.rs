//! Audio/subtitle track model, selection transaction, and
//! persistence-ready preferences (SPI-06, SPI-07, SPI-10, SPI-23).
//!
//! The load-bearing rule (SPI-07 regression): selecting or
//! injecting a subtitle must **never** reset the audio selection,
//! and vice versa. Selection is therefore an immutable
//! [`SelectionPlan`] applied as one transaction with rollback, not
//! two independent mutations. Preferences are separate for audio
//! and subtitles and persist "off" as a real choice.
//!
//! Track metadata is untrusted container data: lists are capped,
//! titles/languages are length-capped and stripped of control
//! and bidi-override characters, and no track is ever hidden
//! because of its codec (SPI-06: DTS/TrueHD tracks list like any
//! other; they decode to PCM).

/// Hard cap on tracks kept from one file (SPI-23: containers with
/// 85+ subtitle tracks exist; thousands are hostile/corrupt).
pub const MAX_TRACKS: usize = 256;
/// Cap on a track title's length in chars.
pub const MAX_TRACK_TITLE_CHARS: usize = 120;
/// Cap on a language tag's length in chars.
pub const MAX_TRACK_LANG_CHARS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Audio,
    Subtitle,
    Video,
}

/// One track as reported by the engine (mpv `track-list`).
/// `id` is mpv's per-file track id — valid only for this load,
/// never persisted; preferences persist language/identity instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackInfo {
    pub id: i64,
    pub kind: TrackKind,
    /// Raw codec string from the container (`hevc`, `dts`,
    /// `truehd`, `subrip`, …), lowercased, capped.
    pub codec: String,
    /// Language tag as supplied (`eng`, `en`, `es-419`, `ara`, …).
    pub lang: Option<String>,
    pub title: Option<String>,
    pub selected: bool,
    pub external: bool,
    pub forced: bool,
    pub is_default: bool,
    /// mpv `hearing-impaired` flag (SDH/CC), when reported.
    pub hearing_impaired: bool,
    /// mpv `visual-impaired` flag (descriptive audio), when reported.
    pub visual_impaired: bool,
    pub channels: Option<u32>,
}

impl TrackInfo {
    /// Sanitizing constructor for untrusted container metadata.
    pub fn new(id: i64, kind: TrackKind, codec: &str) -> Self {
        Self {
            id,
            kind,
            codec: sanitize(codec, 32).to_ascii_lowercase(),
            lang: None,
            title: None,
            selected: false,
            external: false,
            forced: false,
            is_default: false,
            hearing_impaired: false,
            visual_impaired: false,
            channels: None,
        }
    }

    pub fn with_lang(mut self, lang: Option<&str>) -> Self {
        self.lang = lang
            .map(|l| sanitize(l, MAX_TRACK_LANG_CHARS))
            .filter(|l| !l.is_empty());
        self
    }

    pub fn with_title(mut self, title: Option<&str>) -> Self {
        self.title = title
            .map(|t| sanitize(t, MAX_TRACK_TITLE_CHARS))
            .filter(|t| !t.is_empty());
        self
    }

    /// Commentary/descriptive tracks are never auto-selected
    /// (manual selection still lists them). Token/phrase based:
    /// a bare "director" is not commentary — "Director's Cut"
    /// is the main feature (P1-4).
    pub fn is_commentary_like(&self) -> bool {
        if self.visual_impaired {
            return true;
        }
        let tokens = title_tokens(self.title.as_deref());
        tokens
            .iter()
            .any(|t| t == "commentary" || t == "descriptive")
            || has_phrase(&tokens, &["audio", "description"])
            || has_phrase(&tokens, &["described", "video"])
    }

    /// SDH/HI/CC subtitle, from the title (containers rarely
    /// flag it; mpv's `hearing-impaired` flag is parsed when present).
    /// Demoted below full subtitles in auto-selection unless
    /// [`TrackPreferences::prefer_sdh`] promotes it, and never
    /// excluded either way: an SDH-only match still satisfies a
    /// language preference.
    pub fn is_sdh_like(&self) -> bool {
        if self.hearing_impaired {
            return true;
        }
        let tokens = title_tokens(self.title.as_deref());
        // `hoh` (hard of hearing) and a bare `hearing` token
        // ("English Hearing", "Hard of Hearing") are SDH markers
        // external-subtitle ranking already recognizes; missing
        // them here auto-picked such an embedded track as the
        // full subtitle (and `prefer_sdh` could not promote it).
        tokens
            .iter()
            .any(|t| matches!(t.as_str(), "sdh" | "hi" | "cc" | "hoh" | "hearing"))
            || has_phrase(&tokens, &["closed", "caption"])
            || has_phrase(&tokens, &["closed", "captions"])
    }

    /// Forced subtitle: the container flag, or a title marker
    /// when the flag is absent ("English Forced", signs/songs).
    pub fn is_forced_like(&self) -> bool {
        if self.forced {
            return true;
        }
        let tokens = title_tokens(self.title.as_deref());
        tokens.iter().any(|t| t == "forced")
            || has_phrase(&tokens, &["signs", "songs"])
            || has_phrase(&tokens, &["signs", "and", "songs"])
    }

    /// Display label: never a bare "Unknown" when the container
    /// gave us anything (SPI-10); codec is shown explicitly for
    /// formats users ask about (DTS/TrueHD, SPI-06).
    pub fn label(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(title) = &self.title {
            parts.push(title.clone());
        } else if let Some(lang) = &self.lang {
            parts.push(lang.clone());
        }
        if !self.codec.is_empty() {
            parts.push(codec_label(&self.codec));
        }
        if let Some(channels) = self.channels {
            if self.kind == TrackKind::Audio && channels > 0 {
                parts.push(format!("{channels}ch"));
            }
        }
        if self.forced {
            parts.push("forced".to_owned());
        }
        if parts.is_empty() {
            format!("Track {}", self.id)
        } else {
            parts.join(" · ")
        }
    }
}

/// Lowercase alphanumeric title tokens, for kind detection
/// that must not fire on substrings ("Chicago" is not "hi"+"cc").
fn title_tokens(title: Option<&str>) -> Vec<String> {
    title
        .unwrap_or("")
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

fn has_phrase(tokens: &[String], phrase: &[&str]) -> bool {
    tokens
        .windows(phrase.len())
        .any(|window| window.iter().map(String::as_str).eq(phrase.iter().copied()))
}

fn sanitize(text: &str, max_chars: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control() && !is_bidi_control(*c))
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Bidi controls that must never reach a track label (I-2):
/// embeddings/overrides (U+202A–202E), isolates (U+2066–2069),
/// LRM/RLM (U+200E/200F) and ALM (U+061C). They are category
/// Cf, so `char::is_control` misses them, and a hostile
/// container could render a label that reads as a different
/// string than it contains. ZWNJ/ZWJ (U+200C/200D) are
/// legitimate joining controls and are kept.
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

/// Plain codec names for labels/badges.
pub fn codec_label(codec: &str) -> String {
    match codec.to_ascii_lowercase().as_str() {
        "dts" => "DTS".to_owned(),
        "truehd" => "Dolby TrueHD".to_owned(),
        "eac3" => "Dolby Digital Plus".to_owned(),
        "ac3" => "Dolby Digital".to_owned(),
        "aac" => "AAC".to_owned(),
        "flac" => "FLAC".to_owned(),
        "opus" => "Opus".to_owned(),
        "hevc" | "h265" => "HEVC".to_owned(),
        "av1" => "AV1".to_owned(),
        "h264" | "avc" => "H.264".to_owned(),
        other => other.to_ascii_uppercase(),
    }
}

// --- mpv `track-list` node parsing (T2-4) -----------------------
//
// libmpv reports `track-list` as an `MPV_FORMAT_NODE` tree: an
// array of maps (`id`, `type`, `codec`, `title`, `lang`,
// `selected`, `external`, `forced`, `default`,
// `demux-channel-count`, …). The FFI walker in `libmpv.rs` copies
// that tree into the owned [`TrackNode`] below under hard bounds
// (node budget, depth, string length); this pure parser then
// turns it into [`TrackInfo`]s. Keeping the parser pure and
// ungated means the fixture tests run in the default build — the
// FFI walker itself remains unverified against a real DLL
// (E5 in `docs/PLAYER_SPIKE.md`), and nothing here claims
// otherwise.

/// Owned copy of one mpv node value. Only the shapes
/// `track-list` uses; byte arrays and unknown formats arrive as
/// [`TrackNode::Null`].
#[derive(Debug, Clone, PartialEq)]
pub enum TrackNode {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<TrackNode>),
    Map(Vec<(String, TrackNode)>),
}

impl TrackNode {
    fn get<'a>(&'a self, key: &str) -> Option<&'a TrackNode> {
        match self {
            Self::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            Self::Float(f) if f.is_finite() && f.fract() == 0.0 => Some(*f as i64),
            _ => None,
        }
    }

    fn as_bool(&self) -> bool {
        match self {
            Self::Bool(b) => *b,
            Self::Int(i) => *i != 0,
            _ => false,
        }
    }
}

/// Result of parsing a `track-list` node: the sanitized tracks
/// plus honest counts of what was dropped and why. Playback never
/// fails because a container's track metadata is bloated or
/// malformed — excess/malformed entries are counted, not fatal.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedTrackList {
    pub tracks: Vec<TrackInfo>,
    /// Entries dropped by the [`MAX_TRACKS`] cap / id dedupe.
    pub dropped: usize,
    /// Entries skipped as malformed (not a map, missing/non-positive
    /// `id`, unknown `type`).
    pub malformed: usize,
}

/// Parse an mpv `track-list` node tree into sanitized tracks.
///
/// Bounded by construction: at most [`MAX_TRACKS`] tracks are
/// kept (via [`sanitize_track_list`]), every string passes the
/// [`TrackInfo`] sanitizers, channel counts are clamped to a
/// plausible range, and a non-array root yields an empty list
/// (mpv reports an unavailable property that way before a file
/// loads). Unknown map keys are ignored, so future mpv fields do
/// not break parsing.
pub fn parse_track_list(node: &TrackNode) -> ParsedTrackList {
    let TrackNode::Array(entries) = node else {
        return ParsedTrackList::default();
    };
    let mut parsed = ParsedTrackList::default();
    let mut tracks = Vec::with_capacity(entries.len().min(MAX_TRACKS));
    for entry in entries {
        let Some(track) = parse_track_entry(entry) else {
            parsed.malformed += 1;
            continue;
        };
        tracks.push(track);
    }
    let (tracks, dropped) = sanitize_track_list(tracks);
    parsed.tracks = tracks;
    parsed.dropped = dropped;
    parsed
}

fn parse_track_entry(entry: &TrackNode) -> Option<TrackInfo> {
    if !matches!(entry, TrackNode::Map(_)) {
        return None;
    }
    let id = entry.get("id")?.as_int()?;
    if id <= 0 {
        return None;
    }
    let kind = match entry.get("type")?.as_str()? {
        "audio" => TrackKind::Audio,
        "sub" | "subtitle" => TrackKind::Subtitle,
        "video" => TrackKind::Video,
        _ => return None,
    };
    let codec = entry.get("codec").and_then(TrackNode::as_str).unwrap_or("");
    let mut track = TrackInfo::new(id, kind, codec)
        .with_lang(entry.get("lang").and_then(TrackNode::as_str))
        .with_title(entry.get("title").and_then(TrackNode::as_str));
    track.selected = entry.get("selected").is_some_and(TrackNode::as_bool);
    track.external = entry.get("external").is_some_and(TrackNode::as_bool);
    track.forced = entry.get("forced").is_some_and(TrackNode::as_bool);
    track.is_default = entry.get("default").is_some_and(TrackNode::as_bool);
    track.hearing_impaired = entry
        .get("hearing-impaired")
        .is_some_and(TrackNode::as_bool);
    track.visual_impaired = entry.get("visual-impaired").is_some_and(TrackNode::as_bool);
    // mpv names this `demux-channel-count`; accept the older
    // `audio-channels` spelling too. Clamp: a container claiming
    // 4 billion channels is lying, and the label must stay sane.
    track.channels = entry
        .get("demux-channel-count")
        .or_else(|| entry.get("audio-channels"))
        .and_then(TrackNode::as_int)
        .and_then(|c| u32::try_from(c).ok())
        .filter(|c| (1..=64).contains(c));
    Some(track)
}

/// Cap + dedupe a raw track list. First occurrence of an id wins;
/// excess tracks are dropped and counted, never an error —
/// playback must not fail because a container is bloated.
pub fn sanitize_track_list(tracks: Vec<TrackInfo>) -> (Vec<TrackInfo>, usize) {
    let mut kept: Vec<TrackInfo> = Vec::with_capacity(tracks.len().min(MAX_TRACKS));
    let mut dropped = 0;
    for track in tracks {
        if kept.len() >= MAX_TRACKS
            || kept
                .iter()
                .any(|t| t.id == track.id && t.kind == track.kind)
        {
            dropped += 1;
        } else {
            kept.push(track);
        }
    }
    (kept, dropped)
}

/// An immutable selection change. `None` field = leave that kind
/// untouched (the SPI-07 guarantee); `Some(None)` = turn it off;
/// `Some(Some(id))` = select that track.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SelectionPlan {
    pub audio: Option<Option<i64>>,
    pub subtitle: Option<Option<i64>>,
}

impl SelectionPlan {
    pub fn audio_only(id: Option<i64>) -> Self {
        Self {
            audio: Some(id),
            subtitle: None,
        }
    }
    pub fn subtitle_only(id: Option<i64>) -> Self {
        Self {
            audio: None,
            subtitle: Some(id),
        }
    }
}

/// Current selection, as ids into the current track list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrackSelection {
    pub audio: Option<i64>,
    pub subtitle: Option<i64>,
}

impl TrackSelection {
    pub fn from_tracks(tracks: &[TrackInfo]) -> Self {
        let mut selection = Self::default();
        for track in tracks.iter().filter(|t| t.selected) {
            match track.kind {
                TrackKind::Audio => selection.audio = Some(track.id),
                TrackKind::Subtitle => selection.subtitle = Some(track.id),
                TrackKind::Video => {}
            }
        }
        selection
    }

    /// Validate a plan against the known tracks. Selecting an id
    /// that does not exist (stale list from a previous file) is
    /// rejected before anything is applied — the transaction
    /// never half-applies on a validation error.
    pub fn validate(&self, plan: &SelectionPlan, tracks: &[TrackInfo]) -> Result<(), &'static str> {
        for (choice, kind) in [
            (plan.audio, TrackKind::Audio),
            (plan.subtitle, TrackKind::Subtitle),
        ] {
            if let Some(Some(id)) = choice {
                if !tracks.iter().any(|t| t.id == id && t.kind == kind) {
                    return Err("selected track is not in the current track list");
                }
            }
        }
        Ok(())
    }

    /// The selection that would result from applying `plan`.
    pub fn applied(&self, plan: &SelectionPlan) -> Self {
        Self {
            audio: plan.audio.unwrap_or(self.audio),
            subtitle: plan.subtitle.unwrap_or(self.subtitle),
        }
    }
}

/// The user's manual track picks for one load, per kind
/// (`None` field = no manual pick; `Some(None)` = manually off).
///
/// Preference re-resolution runs on every engine track-list
/// report — including the echo of the user's own manual
/// selection, whose `selected` flags differ from the stored
/// list. Without this record that echo re-applies the stored
/// preference and silently undoes the manual pick (P2-8). A
/// manual pick therefore wins over preferences for the rest of
/// the load; a new load (or an explicit preference change)
/// clears it so preferences re-apply, which is what stream
/// fallback continuity relies on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ManualSelection {
    audio: Option<Option<i64>>,
    subtitle: Option<Option<i64>>,
}

impl ManualSelection {
    /// Record the kinds a successfully applied manual plan
    /// touched; untouched kinds keep any earlier pick.
    pub fn record(&mut self, plan: &SelectionPlan) {
        if plan.audio.is_some() {
            self.audio = plan.audio;
        }
        if plan.subtitle.is_some() {
            self.subtitle = plan.subtitle;
        }
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// A manual pick is honoured only while it still names a
    /// track in the current list (ids are per file): a pick
    /// whose track vanished is dropped, not resurrected, and
    /// preference resolution decides that kind again. Manually
    /// off (`Some(None)`) is always honourable.
    fn honoured(
        choice: Option<Option<i64>>,
        kind: TrackKind,
        tracks: &[TrackInfo],
    ) -> Option<Option<i64>> {
        match choice {
            Some(Some(id)) if !tracks.iter().any(|t| t.id == id && t.kind == kind) => None,
            other => other,
        }
    }

    /// Overlay manual picks on a preference-resolved plan.
    /// Picks that no longer name a listed track are dropped
    /// from the record as well as from the plan.
    pub fn overlay(&mut self, plan: SelectionPlan, tracks: &[TrackInfo]) -> SelectionPlan {
        self.audio = Self::honoured(self.audio, TrackKind::Audio, tracks);
        self.subtitle = Self::honoured(self.subtitle, TrackKind::Subtitle, tracks);
        SelectionPlan {
            audio: self.audio.or(plan.audio),
            subtitle: self.subtitle.or(plan.subtitle),
        }
    }

    /// Overlay manual picks on an engine-reported selection
    /// (the identical-list echo path, where no plan is built).
    pub fn overlay_selection(
        &mut self,
        selection: TrackSelection,
        tracks: &[TrackInfo],
    ) -> TrackSelection {
        let plan = self.overlay(SelectionPlan::default(), tracks);
        selection.applied(&plan)
    }
}

// --- Stable subtitle identity for sync scoping ------------------
//
// A persisted timing correction is scoped to one subtitle track
// (see `lighthouse_core::SubtitleSyncScope`), but mpv's track `id`
// is per-load and must never be persisted. The stable key below
// is derived from the track's own descriptor — normalized
// language, codec, forced/external flags, normalized title — so
// the same embedded track in the same release re-derives the
// same key next session, while a different language/title/codec
// track derives a different one. (External subtitles use their
// addon subtitle id as the key instead; the app passes that
// through `SubtitleTrackIdentity::new` directly.)

/// Stable scope key for one subtitle track, or `None` for
/// non-subtitle tracks. Deterministic and mpv-id-free: the same
/// descriptor always yields the same key, whatever id the engine
/// assigned this load.
pub fn subtitle_track_key(track: &TrackInfo) -> Option<String> {
    if track.kind != TrackKind::Subtitle {
        return None;
    }
    // Escape key separators in every descriptor field, not
    // just the title: `lang`/`codec` are container strings too,
    // and an unescaped `|`/`=` in one could forge the following
    // key segments and collide with a different track's scope.
    // Normal values (no %|=/#) keep their historical key
    // byte-for-byte, so existing scopes do not move.
    fn escape_key_field(field: &str) -> String {
        field
            .replace('%', "%25")
            .replace('|', "%7C")
            .replace('=', "%3D")
            .replace('#', "%23")
    }
    let lang = escape_key_field(
        &track
            .lang
            .as_deref()
            .map(normalize_lang)
            .filter(|lang| !lang.is_empty())
            .unwrap_or_else(|| "und".to_owned()),
    );
    // Escape instead of blanking: blanking made "Arabic=Full"
    // and "Arabic Full" the same scope, so a correction could
    // leak onto a different track.
    let title = track
        .title
        .as_deref()
        .map(|title| {
            escape_key_field(
                &title
                    .to_ascii_lowercase()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" "),
            )
        })
        .unwrap_or_default();
    let mut key = format!(
        "embedded|lang={lang}|codec={}|forced={}|external={}|title={}",
        escape_key_field(&track.codec),
        u8::from(track.forced),
        u8::from(track.external),
        title.trim()
    );
    // Appended only when set, so existing scopes do not move;
    // an SDH/descriptive twin is a different scope from its
    // unflagged twin even with identical title/language.
    if track.hearing_impaired {
        key.push_str("|hi=1");
    }
    if track.visual_impaired {
        key.push_str("|vi=1");
    }
    Some(key)
}

/// Stable keys for a whole track list, parallel to `tracks`
/// (`None` for non-subtitles). Identical descriptors — two
/// indistinguishable embedded tracks — are disambiguated by
/// occurrence order (`#2`, `#3`, …; the first stays unsuffixed),
/// so a correction for one cannot leak onto its twin. Order is
/// the container's track order, which is stable for a release.
pub fn subtitle_track_keys(tracks: &[TrackInfo]) -> Vec<Option<String>> {
    let mut seen: Vec<String> = Vec::new();
    tracks
        .iter()
        .map(|track| {
            let key = subtitle_track_key(track)?;
            let occurrence = seen.iter().filter(|prior| *prior == &key).count();
            seen.push(key.clone());
            Some(if occurrence == 0 {
                key
            } else {
                format!("{key}#{}", occurrence + 1)
            })
        })
        .collect()
}

/// The scoped-persistence identity of the subtitle track with
/// mpv id `track_id` in the current list, or `None` if no such
/// subtitle track exists. Language is canonicalized by
/// `lighthouse_core` (`ara` and `ar` are one scope).
pub fn subtitle_sync_identity(
    tracks: &[TrackInfo],
    track_id: i64,
) -> Option<lighthouse_core::SubtitleTrackIdentity> {
    let keys = subtitle_track_keys(tracks);
    tracks
        .iter()
        .zip(keys)
        .find(|(track, _)| track.id == track_id && track.kind == TrackKind::Subtitle)
        .and_then(|(track, key)| {
            lighthouse_core::SubtitleTrackIdentity::new(key?, track.lang.as_deref()).ok()
        })
}

/// Subtitle preference: "off" is a persisted choice, distinct
/// from "no preference" (SPI-07 next-episode carryover).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SubtitlePreference {
    /// No stored preference: use defaults/forced rules.
    #[default]
    Unset,
    Off,
    Language(String),
}

/// Separate, persistence-ready audio/subtitle preferences.
/// Plain data only — the app stores it per profile/title.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackPreferences {
    pub audio_language: Option<String>,
    pub subtitle: SubtitlePreference,
    /// Show forced subtitles in the chosen audio language when
    /// full subtitles are off/automatic (P2-7). Under an explicit
    /// subtitle language, full tracks rank above forced ones in
    /// that language regardless of this flag.
    pub forced_subtitles: bool,
    /// Prefer SDH/HI/CC subtitles over full subtitles in the
    /// preferred subtitle language. `false` (the default)
    /// demotes SDH below full; neither setting excludes the
    /// other kind, and neither changes the forced-subtitle
    /// rules: forced tracks still rank below full/SDH under an
    /// explicit language, and the off/automatic forced pick
    /// stays keyed to the chosen audio language with non-SDH
    /// forced above forced+SDH.
    pub prefer_sdh: bool,
}

/// Normalize a language tag for comparison: lowercase, `_`→`-`,
/// and map ISO 639-2 codes to 639-1 so `eng` matches `en`.
/// The alias table mirrors `lighthouse_core::canonical_language_tag`
/// exactly (57 primaries, incl. bibliographic variants like
/// `per`/`fre`/`chi`): a narrower table here made preference
/// matching miss tracks (`fa` vs `fas`, `he` vs `heb`) that
/// stream ranking and core sync identity already recognized
/// (I-5/P2-8). Variant subtags are preserved (`zho-Hant` →
/// `zh-hant`, `es-419` stays `es-419`).
pub fn normalize_lang(lang: &str) -> String {
    let lower = lang.trim().to_ascii_lowercase().replace('_', "-");
    let (primary, rest) = match lower.split_once('-') {
        Some((p, r)) => (p, Some(r)),
        None => (lower.as_str(), None),
    };
    let primary = match primary {
        "eng" => "en",
        "ara" => "ar",
        "spa" => "es",
        "fra" | "fre" => "fr",
        "deu" | "ger" => "de",
        "ita" => "it",
        "por" => "pt",
        "rus" => "ru",
        "jpn" => "ja",
        "kor" => "ko",
        "zho" | "chi" => "zh",
        "hin" => "hi",
        "tur" => "tr",
        "nld" | "dut" => "nl",
        "pol" => "pl",
        "swe" => "sv",
        "dan" => "da",
        "nor" => "no",
        "fin" => "fi",
        "fas" | "per" => "fa",
        "urd" => "ur",
        "ben" => "bn",
        "tam" => "ta",
        "tel" => "te",
        "mar" => "mr",
        "ukr" => "uk",
        "ces" | "cze" => "cs",
        "ell" | "gre" => "el",
        "heb" => "he",
        "ind" => "id",
        "msa" | "may" => "ms",
        "vie" => "vi",
        "tha" => "th",
        "aze" => "az",
        "kat" | "geo" => "ka",
        "hye" | "arm" => "hy",
        "eus" | "baq" => "eu",
        "glg" => "gl",
        "cat" => "ca",
        "hrv" => "hr",
        "srp" => "sr",
        "bul" => "bg",
        "mkd" | "mac" => "mk",
        "slk" | "slo" => "sk",
        "slv" => "sl",
        "lit" => "lt",
        "lav" => "lv",
        "est" => "et",
        "hun" => "hu",
        "ron" | "rum" => "ro",
        "isl" | "ice" => "is",
        "gle" => "ga",
        "cym" | "wel" => "cy",
        "bel" => "be",
        "pus" => "ps",
        "snd" => "sd",
        "kur" => "ku",
        other => other,
    };
    match rest {
        Some(rest) => format!("{primary}-{rest}"),
        None => primary.to_owned(),
    }
}

/// Language match score: exact tag (incl. region, `es-419`) beats
/// primary-language match (`es`), which beats no match. A stored
/// `es-419` preference must not silently pick `es-es` over `es-419`
/// (SPI-08 variant correctness). Unknown tags (`und`/`mul`/`zxx`,
/// empty, absent) never match anything, including themselves.
fn lang_score(track_lang: Option<&str>, wanted: &str) -> i32 {
    let Some(track_lang) = track_lang else {
        return 0;
    };
    let track = normalize_lang(track_lang);
    let wanted = normalize_lang(wanted);
    let unknown = |tag: &str| matches!(tag.split('-').next(), Some("" | "und" | "mul" | "zxx"));
    if unknown(&track) || unknown(&wanted) {
        0
    } else if track == wanted {
        100
    } else if track.split('-').next() == wanted.split('-').next() {
        50
    } else {
        0
    }
}

/// Audio codec tier for quality tie-breaks: lossless above
/// high-bitrate lossy above legacy lossy. Only ever a tie-break
/// under language match and channel count.
fn audio_codec_tier(codec: &str) -> i32 {
    match codec {
        "truehd" | "mlp" | "flac" | "alac" | "wavpack" | "tta" | "ape" => 9,
        c if c.starts_with("pcm") => 9,
        "dts" => 7,
        "eac3" | "opus" => 6,
        "ac3" => 5,
        "aac" | "vorbis" => 4,
        "mp3" => 3,
        "" => 0,
        _ => 2,
    }
}

/// Subtitle codec tier: text formats (sync/drift applies, cheap
/// to render) above bitmap formats.
fn subtitle_codec_tier(codec: &str) -> i32 {
    match codec {
        "ass" | "ssa" => 5,
        "subrip" | "srt" | "webvtt" | "vtt" => 4,
        "mov_text" | "tx3g" => 3,
        "hdmv_pgs_subtitle" | "pgs" | "dvd_subtitle" | "vobsub" | "dvb_subtitle" | "xsub" => 1,
        "" => 0,
        _ => 2,
    }
}

/// First-wins maximum: a candidate replaces the incumbent only
/// on a strictly greater score, so exact ties keep the earliest
/// track in list order — never `max_by_key`'s last-wins (P1-4).
fn pick_best<'a, S: Ord>(
    candidates: impl Iterator<Item = &'a TrackInfo>,
    score: impl Fn(&TrackInfo) -> Option<S>,
) -> Option<&'a TrackInfo> {
    let mut best: Option<(&TrackInfo, S)> = None;
    for track in candidates {
        let Some(score) = score(track) else { continue };
        if best
            .as_ref()
            .is_none_or(|(_, incumbent)| score > *incumbent)
        {
            best = Some((track, score));
        }
    }
    best.map(|(track, _)| track)
}

/// Auto-pick audio for an explicit language preference.
/// Language match is required (no match → `None`, the engine's
/// choice stands; audio has no "off"), and commentary-like
/// tracks never satisfy the preference. Rank, in order: exact
/// variant over primary match, channel count, codec tier,
/// default flag, then list order.
fn pick_audio<'a>(tracks: &'a [TrackInfo], wanted: &str) -> Option<&'a TrackInfo> {
    pick_best(tracks.iter().filter(|t| t.kind == TrackKind::Audio), |t| {
        let lang = lang_score(t.lang.as_deref(), wanted);
        if lang == 0 || t.is_commentary_like() {
            return None;
        }
        let quality = i32::try_from(t.channels.unwrap_or(0).min(64)).unwrap_or(0) * 10
            + audio_codec_tier(&t.codec);
        Some((lang, quality, i32::from(t.is_default)))
    })
}

/// Auto-pick subtitles for an explicit language preference.
/// Language match is required and commentary never satisfies
/// it. Kind rank: full and SDH (full dialogue, with cues for
/// SDH) above forced-only, ordered between themselves by
/// `prefer_sdh` — SDH first when preferred, demoted below full
/// otherwise. Forced rank is unaffected by `prefer_sdh`, and
/// no kind is excluded, so any of them alone still matches.
/// Then codec tier, default flag, list order.
fn pick_subtitle<'a>(
    tracks: &'a [TrackInfo],
    wanted: &str,
    prefer_sdh: bool,
) -> Option<&'a TrackInfo> {
    pick_best(
        tracks.iter().filter(|t| t.kind == TrackKind::Subtitle),
        |t| {
            let lang = lang_score(t.lang.as_deref(), wanted);
            if lang == 0 || t.is_commentary_like() {
                return None;
            }
            let kind = match (t.is_forced_like(), t.is_sdh_like()) {
                (false, false) => {
                    if prefer_sdh {
                        2
                    } else {
                        3
                    }
                }
                (false, true) => {
                    if prefer_sdh {
                        3
                    } else {
                        2
                    }
                }
                (true, false) => 1,
                (true, true) => 0,
            };
            Some((
                lang,
                kind,
                subtitle_codec_tier(&t.codec),
                i32::from(t.is_default),
            ))
        },
    )
}

/// Auto-pick a forced subtitle in the chosen audio language
/// (P2-7): forced kind and language match both required,
/// commentary excluded, non-SDH above SDH, then codec tier,
/// default flag, list order. `prefer_sdh` deliberately does
/// not apply here: a forced track is a signs/songs supplement
/// to the audio, not the full-subtitle choice SDH preference
/// is about.
fn pick_forced<'a>(tracks: &'a [TrackInfo], audio_lang: &str) -> Option<&'a TrackInfo> {
    pick_best(
        tracks.iter().filter(|t| t.kind == TrackKind::Subtitle),
        |t| {
            let lang = lang_score(t.lang.as_deref(), audio_lang);
            if lang == 0 || !t.is_forced_like() || t.is_commentary_like() {
                return None;
            }
            Some((
                lang,
                i32::from(!t.is_sdh_like()),
                subtitle_codec_tier(&t.codec),
                i32::from(t.is_default),
            ))
        },
    )
}

/// Resolve preferences against a file's tracks into a plan.
/// Audio and subtitle resolve independently — resolving one can
/// never disturb the other (SPI-07) — except that forced
/// subtitles key off the chosen audio language (P2-7).
///
/// Deterministic auto-pick rules (P1-4/P2-7):
/// - No audio preference, or no non-commentary track in the
///   preferred language: audio field is `None` (leave the
///   engine's choice; never override it with an arbitrary or
///   wrong-language track).
/// - Explicit subtitle language with no matching
///   non-commentary track: `Some(None)` — subtitles off rather
///   than a wrong-language track — unless there are no
///   subtitle tracks at all, which is `None`. Within the
///   language, `prefer_sdh` orders SDH above full subtitles
///   when set and demotes it below full when not; forced
///   tracks rank below both either way.
/// - `Off`/`Unset` with forced subtitles enabled: the forced
///   track in the chosen audio language (preference-picked
///   audio, else engine-selected, else default, else first
///   non-commentary audio). No such track: `Off` stays
///   `Some(None)`, `Unset` leaves the engine choice (`None`).
/// - All ties resolve to the earliest track in list order.
pub fn resolve_preferences(tracks: &[TrackInfo], prefs: &TrackPreferences) -> SelectionPlan {
    let picked_audio = prefs
        .audio_language
        .as_deref()
        .and_then(|lang| pick_audio(tracks, lang));
    let audio = picked_audio.map(|t| Some(t.id));

    // The audio language that will actually play, for forced
    // keying: preference pick first, then what the engine
    // selected / the container default / the first main track.
    let chosen_audio_lang = picked_audio.and_then(|t| t.lang.as_deref()).or_else(|| {
        // Engine-selected audio is what will play, even if
        // commentary; default/first fallbacks skip commentary.
        let main_audios = || {
            tracks
                .iter()
                .filter(|t| t.kind == TrackKind::Audio && !t.is_commentary_like())
        };
        tracks
            .iter()
            .find(|t| t.kind == TrackKind::Audio && t.selected)
            .or_else(|| main_audios().find(|t| t.is_default))
            .or_else(|| main_audios().next())
            .and_then(|t| t.lang.as_deref())
    });
    let forced_pick = || {
        if !prefs.forced_subtitles {
            return None;
        }
        chosen_audio_lang.and_then(|lang| pick_forced(tracks, lang))
    };

    let subtitle = match &prefs.subtitle {
        SubtitlePreference::Off => Some(forced_pick().map(|t| t.id)),
        SubtitlePreference::Language(lang) => {
            if tracks.iter().any(|t| t.kind == TrackKind::Subtitle) {
                Some(pick_subtitle(tracks, lang, prefs.prefer_sdh).map(|t| t.id))
            } else {
                None
            }
        }
        SubtitlePreference::Unset => forced_pick().map(|t| Some(t.id)),
    };
    SelectionPlan { audio, subtitle }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: i64, kind: TrackKind, codec: &str, lang: &str) -> TrackInfo {
        TrackInfo::new(id, kind, codec).with_lang(Some(lang))
    }

    #[test]
    fn track_list_is_capped_deduped_and_sanitized() {
        let mut tracks: Vec<TrackInfo> = (0..1000)
            .map(|i| track(i, TrackKind::Subtitle, "subrip", "eng"))
            .collect();
        tracks.push(track(0, TrackKind::Subtitle, "subrip", "eng")); // dup id
        let (kept, dropped) = sanitize_track_list(tracks);
        assert_eq!(kept.len(), MAX_TRACKS);
        assert_eq!(dropped, 1001 - MAX_TRACKS);

        let evil = TrackInfo::new(1, TrackKind::Audio, "dts")
            .with_title(Some(&format!("Hi\u{7}\u{1b}[31m{}", "x".repeat(500))));
        let title = evil.title.unwrap();
        assert!(title.chars().count() <= MAX_TRACK_TITLE_CHARS);
        assert!(!title.contains('\u{7}'));
    }

    #[test]
    fn labels_never_bare_unknown_and_show_dts_truehd() {
        let dts = track(2, TrackKind::Audio, "dts", "eng");
        assert_eq!(dts.label(), "eng · DTS");
        let bare = TrackInfo::new(7, TrackKind::Subtitle, "");
        assert_eq!(bare.label(), "Track 7");
    }

    #[test]
    fn subtitle_plan_never_touches_audio_spi07() {
        let current = TrackSelection {
            audio: Some(2),
            subtitle: None,
        };
        let plan = SelectionPlan::subtitle_only(Some(5));
        assert_eq!(current.applied(&plan).audio, Some(2));
        let off = SelectionPlan::subtitle_only(None);
        assert_eq!(
            current.applied(&off),
            TrackSelection {
                audio: Some(2),
                subtitle: None
            }
        );
    }

    #[test]
    fn validate_rejects_stale_ids_before_applying() {
        let tracks = vec![track(1, TrackKind::Audio, "aac", "eng")];
        let current = TrackSelection::default();
        assert!(current
            .validate(&SelectionPlan::audio_only(Some(99)), &tracks)
            .is_err());
        // Right id, wrong kind is also stale.
        assert!(current
            .validate(&SelectionPlan::subtitle_only(Some(1)), &tracks)
            .is_err());
        assert!(current
            .validate(&SelectionPlan::audio_only(Some(1)), &tracks)
            .is_ok());
        assert!(current
            .validate(&SelectionPlan::subtitle_only(None), &tracks)
            .is_ok());
    }

    #[test]
    fn preferences_resolve_independently_with_variants() {
        let tracks = vec![
            track(1, TrackKind::Audio, "aac", "spa"),
            track(2, TrackKind::Audio, "truehd", "eng"),
            track(3, TrackKind::Subtitle, "subrip", "es-es"),
            track(4, TrackKind::Subtitle, "subrip", "es-419"),
            track(5, TrackKind::Subtitle, "subrip", "eng"),
        ];
        let prefs = TrackPreferences {
            audio_language: Some("en".to_owned()),
            subtitle: SubtitlePreference::Language("es-419".to_owned()),
            forced_subtitles: true,
            prefer_sdh: false,
        };
        let plan = resolve_preferences(&tracks, &prefs);
        assert_eq!(plan.audio, Some(Some(2))); // eng == en
        assert_eq!(plan.subtitle, Some(Some(4))); // exact variant wins

        // Subtitle-off persists and does not disturb audio choice.
        let prefs = TrackPreferences {
            subtitle: SubtitlePreference::Off,
            ..prefs
        };
        let plan = resolve_preferences(&tracks, &prefs);
        assert_eq!(plan.subtitle, Some(None));
        assert_eq!(plan.audio, Some(Some(2)));
    }

    // Fixture shaped like mpv's real `track-list` node tree
    // (array of maps). Mock/fixture only — no real DLL was run.
    fn node_track(id: i64, kind: &str, codec: &str) -> TrackNode {
        TrackNode::Map(vec![
            ("id".to_owned(), TrackNode::Int(id)),
            ("type".to_owned(), TrackNode::Str(kind.to_owned())),
            ("codec".to_owned(), TrackNode::Str(codec.to_owned())),
            ("src-id".to_owned(), TrackNode::Int(id)),
            ("selected".to_owned(), TrackNode::Bool(false)),
            ("external".to_owned(), TrackNode::Bool(false)),
            ("forced".to_owned(), TrackNode::Bool(false)),
            ("default".to_owned(), TrackNode::Bool(false)),
        ])
    }

    fn set_field(node: &mut TrackNode, key: &str, value: TrackNode) {
        if let TrackNode::Map(entries) = node {
            entries.retain(|(k, _)| k != key);
            entries.push((key.to_owned(), value));
        }
    }

    #[test]
    fn parse_track_list_fixture_audio_sub_video() {
        let mut video = node_track(1, "video", "hevc");
        set_field(&mut video, "selected", TrackNode::Bool(true));
        let mut audio = node_track(2, "audio", "truehd");
        set_field(&mut audio, "lang", TrackNode::Str("eng".to_owned()));
        set_field(&mut audio, "title", TrackNode::Str("Main".to_owned()));
        set_field(&mut audio, "selected", TrackNode::Bool(true));
        set_field(&mut audio, "default", TrackNode::Bool(true));
        set_field(&mut audio, "demux-channel-count", TrackNode::Int(8));
        let mut sub = node_track(3, "sub", "subrip");
        set_field(&mut sub, "lang", TrackNode::Str("ara".to_owned()));
        set_field(&mut sub, "forced", TrackNode::Bool(true));
        set_field(&mut sub, "external", TrackNode::Bool(true));
        // Unknown future keys must be ignored, not fatal.
        set_field(&mut sub, "some-future-field", TrackNode::Float(1.5));

        let parsed = parse_track_list(&TrackNode::Array(vec![video, audio, sub]));
        assert_eq!(parsed.malformed, 0);
        assert_eq!(parsed.dropped, 0);
        assert_eq!(parsed.tracks.len(), 3);
        let audio = &parsed.tracks[1];
        assert_eq!(audio.kind, TrackKind::Audio);
        assert_eq!(audio.codec, "truehd");
        assert_eq!(audio.lang.as_deref(), Some("eng"));
        assert!(audio.selected && audio.is_default);
        assert_eq!(audio.channels, Some(8));
        let sub = &parsed.tracks[2];
        assert_eq!(sub.kind, TrackKind::Subtitle);
        assert!(sub.forced && sub.external && !sub.selected);
        assert_eq!(
            TrackSelection::from_tracks(&parsed.tracks),
            TrackSelection {
                audio: Some(2),
                subtitle: None
            }
        );
    }

    #[test]
    fn parse_track_list_is_bounded_and_counts_malformed() {
        // Non-array root (property unavailable) -> empty, not error.
        assert_eq!(
            parse_track_list(&TrackNode::Null),
            ParsedTrackList::default()
        );
        assert_eq!(
            parse_track_list(&TrackNode::Str("nope".to_owned())),
            ParsedTrackList::default()
        );

        let mut entries: Vec<TrackNode> = (0..1000)
            .map(|i| node_track(i + 1, "sub", "subrip"))
            .collect();
        entries.push(TrackNode::Str("not a map".to_owned()));
        entries.push(node_track(0, "audio", "aac")); // non-positive id
        entries.push(node_track(9999, "data", "bin")); // unknown type
        let mut no_id = node_track(5, "audio", "aac");
        if let TrackNode::Map(fields) = &mut no_id {
            fields.retain(|(k, _)| k != "id");
        }
        entries.push(no_id);
        // Hostile strings / channel counts are sanitized/clamped.
        let mut evil = node_track(4242, "audio", "dts");
        set_field(
            &mut evil,
            "title",
            TrackNode::Str(format!("\u{7}{}", "x".repeat(10_000))),
        );
        set_field(&mut evil, "demux-channel-count", TrackNode::Int(i64::MAX));
        entries.push(evil);

        let parsed = parse_track_list(&TrackNode::Array(entries));
        assert_eq!(parsed.tracks.len(), MAX_TRACKS);
        assert_eq!(parsed.malformed, 4);
        assert!(parsed.dropped >= 1000 - MAX_TRACKS);
        // The evil entry is past the cap; parse it alone to check
        // sanitization rather than cap behaviour.
        let mut evil = node_track(4242, "audio", "dts");
        set_field(
            &mut evil,
            "title",
            TrackNode::Str(format!("\u{7}{}", "x".repeat(10_000))),
        );
        set_field(&mut evil, "demux-channel-count", TrackNode::Int(i64::MAX));
        let parsed = parse_track_list(&TrackNode::Array(vec![evil]));
        let track = &parsed.tracks[0];
        assert!(track.title.as_ref().unwrap().chars().count() <= MAX_TRACK_TITLE_CHARS);
        assert_eq!(track.channels, None);
    }

    #[test]
    fn subtitle_track_key_is_stable_and_mpv_id_free() {
        // Same descriptor, different per-load mpv ids and language
        // spellings: same key (ara normalizes to ar).
        let a = track(3, TrackKind::Subtitle, "subrip", "ara").with_title(Some("Arabic  Full"));
        let b = track(9, TrackKind::Subtitle, "subrip", "ar").with_title(Some("arabic full"));
        assert_eq!(subtitle_track_key(&a), subtitle_track_key(&b));
        // Different language / title / forced: different scope.
        let en = track(3, TrackKind::Subtitle, "subrip", "eng").with_title(Some("Arabic Full"));
        assert_ne!(subtitle_track_key(&a), subtitle_track_key(&en));
        let forced = {
            let mut t = a.clone();
            t.forced = true;
            t
        };
        assert_ne!(subtitle_track_key(&a), subtitle_track_key(&forced));
        let other_title =
            track(3, TrackKind::Subtitle, "subrip", "ara").with_title(Some("Arabic SDH"));
        assert_ne!(subtitle_track_key(&a), subtitle_track_key(&other_title));
        // Non-subtitles have no subtitle scope key.
        assert_eq!(
            subtitle_track_key(&track(1, TrackKind::Audio, "aac", "ara")),
            None
        );
    }

    #[test]
    fn subtitle_track_key_separator_titles_do_not_collide() {
        let a = track(3, TrackKind::Subtitle, "subrip", "ara").with_title(Some("Arabic=Full"));
        let b = track(3, TrackKind::Subtitle, "subrip", "ara").with_title(Some("Arabic Full"));
        assert_ne!(subtitle_track_key(&a), subtitle_track_key(&b));
        let c = track(3, TrackKind::Subtitle, "subrip", "ara").with_title(Some("Arabic|Full"));
        assert_ne!(subtitle_track_key(&a), subtitle_track_key(&c));
        // Separator-bearing codec/lang cannot forge key segments:
        // the forged descriptor keys differently from the track
        // whose segments it imitates, and no raw separator from
        // those fields survives into the key.
        let forged_codec = track(3, TrackKind::Subtitle, "subrip|forced=1", "ara");
        let plain = track(3, TrackKind::Subtitle, "subrip", "ara");
        assert_ne!(
            subtitle_track_key(&forged_codec),
            subtitle_track_key(&plain)
        );
        assert!(subtitle_track_key(&forged_codec)
            .unwrap()
            .contains("codec=subrip%7Cforced%3D1|forced=0"));
        let forged_lang = track(3, TrackKind::Subtitle, "subrip", "ar|codec=ass");
        assert!(subtitle_track_key(&forged_lang)
            .unwrap()
            .contains("lang=ar%7Ccodec%3Dass|codec=subrip"));
        // SDH-flagged twin: different scope, and SDH detection
        // no longer depends on the title spelling it out.
        let mut sdh = b.clone();
        sdh.hearing_impaired = true;
        assert!(sdh.is_sdh_like());
        assert_ne!(subtitle_track_key(&b), subtitle_track_key(&sdh));
        // Descriptive-audio flag parses as commentary-like.
        let mut descriptive = track(1, TrackKind::Audio, "aac", "eng");
        descriptive.visual_impaired = true;
        assert!(descriptive.is_commentary_like());
    }

    #[test]
    fn duplicate_subtitle_descriptors_get_distinct_keys() {
        let twin = |id| track(id, TrackKind::Subtitle, "subrip", "ara");
        let tracks = vec![
            track(1, TrackKind::Audio, "aac", "eng"),
            twin(2),
            twin(3),
            track(4, TrackKind::Subtitle, "subrip", "eng"),
        ];
        let keys = subtitle_track_keys(&tracks);
        assert_eq!(keys[0], None);
        assert!(keys[1].is_some());
        assert_ne!(keys[1], keys[2]);
        assert!(keys[2].as_deref().unwrap().ends_with("#2"));
        assert_ne!(keys[1], keys[3]);
        // Identity lookup by current mpv id yields the stable
        // key + canonical language; unknown/audio ids yield None.
        let identity = subtitle_sync_identity(&tracks, 3).unwrap();
        assert_eq!(identity.track_key(), keys[2].as_deref().unwrap());
        assert_eq!(identity.language().unwrap().as_str(), "ar");
        assert_eq!(subtitle_sync_identity(&tracks, 1), None);
        assert_eq!(subtitle_sync_identity(&tracks, 99), None);
    }

    #[test]
    fn commentary_deprioritized_not_hidden() {
        let mut commentary =
            track(1, TrackKind::Audio, "aac", "eng").with_title(Some("Director commentary"));
        commentary.is_default = true;
        let main = track(2, TrackKind::Audio, "aac", "eng");
        let prefs = TrackPreferences {
            audio_language: Some("en".to_owned()),
            ..Default::default()
        };
        let plan = resolve_preferences(&[commentary, main], &prefs);
        assert_eq!(plan.audio, Some(Some(2)));
    }

    #[test]
    fn manual_selection_overlays_preferences_per_kind() {
        // P2-8: manual subtitle pick wins over the preference
        // plan; untouched audio still resolves by preference.
        let tracks = vec![
            track(1, TrackKind::Audio, "aac", "eng"),
            track(3, TrackKind::Subtitle, "subrip", "ara"),
            track(4, TrackKind::Subtitle, "subrip", "eng"),
        ];
        let mut manual = ManualSelection::default();
        manual.record(&SelectionPlan::subtitle_only(Some(4)));
        let plan = SelectionPlan {
            audio: Some(Some(1)),
            subtitle: Some(Some(3)),
        };
        let overlaid = manual.overlay(plan, &tracks);
        assert_eq!(overlaid.audio, Some(Some(1)));
        assert_eq!(overlaid.subtitle, Some(Some(4)));
        // Manually off is honoured; clear restores preferences.
        manual.record(&SelectionPlan::subtitle_only(None));
        assert_eq!(manual.overlay(plan, &tracks).subtitle, Some(None));
        manual.clear();
        assert_eq!(manual.overlay(plan, &tracks).subtitle, Some(Some(3)));
    }

    #[test]
    fn manual_selection_drops_vanished_track_ids() {
        let mut manual = ManualSelection::default();
        manual.record(&SelectionPlan::subtitle_only(Some(4)));
        let tracks = vec![track(3, TrackKind::Subtitle, "subrip", "ara")];
        let plan = SelectionPlan::subtitle_only(Some(3));
        assert_eq!(manual.overlay(plan, &tracks).subtitle, Some(Some(3)));
        // Stale pick dropped, not kept: overlaying again
        // still yields the preference plan.
        assert_eq!(manual.overlay(plan, &tracks).subtitle, Some(Some(3)));
        // Wrong-kind id is likewise not honoured.
        manual.record(&SelectionPlan::audio_only(Some(3)));
        assert_eq!(
            manual.overlay(SelectionPlan::default(), &tracks).audio,
            None
        );
    }

    // --- P1-4/P2-7: deterministic preference pick ---------------

    fn audio(id: i64, codec: &str, lang: &str, channels: u32) -> TrackInfo {
        let mut t = track(id, TrackKind::Audio, codec, lang);
        t.channels = Some(channels);
        t
    }

    fn sub(id: i64, lang: &str, title: &str) -> TrackInfo {
        track(id, TrackKind::Subtitle, "subrip", lang).with_title(Some(title))
    }

    fn forced_sub(id: i64, lang: &str) -> TrackInfo {
        let mut t = sub(id, lang, "Forced");
        t.forced = true;
        t
    }

    fn prefs(audio: Option<&str>, subtitle: SubtitlePreference, forced: bool) -> TrackPreferences {
        TrackPreferences {
            audio_language: audio.map(str::to_owned),
            subtitle,
            forced_subtitles: forced,
            prefer_sdh: false,
        }
    }

    #[test]
    fn no_preferences_leave_engine_choice_alone() {
        // P1-4 probe: no prefs at all picked the last audio track
        // (spa AAC over eng TrueHD), overriding mpv for nothing.
        let tracks = vec![
            audio(1, "truehd", "eng", 8),
            audio(2, "aac", "spa", 2),
            sub(3, "eng", "English"),
            sub(4, "spa", "Spanish"),
        ];
        let plan = resolve_preferences(&tracks, &TrackPreferences::default());
        assert_eq!(plan, SelectionPlan::default());
    }

    #[test]
    fn language_match_is_required_for_auto_pick() {
        // P1-4 probe: ja/ar prefs with no matching track picked
        // Spanish audio and Spanish subtitles.
        let tracks = vec![
            audio(1, "truehd", "eng", 8),
            audio(2, "aac", "spa", 2),
            sub(3, "eng", "English"),
            sub(4, "spa", "Spanish"),
        ];
        let plan = resolve_preferences(
            &tracks,
            &prefs(Some("ja"), SubtitlePreference::Language("ar".into()), true),
        );
        // Audio cannot be "off": leave the engine's choice.
        assert_eq!(plan.audio, None);
        // Subtitles can: a wrong-language track is never
        // auto-shown for an explicit language preference.
        assert_eq!(plan.subtitle, Some(None));

        // No subtitle tracks at all: nothing to turn off.
        let plan = resolve_preferences(
            &tracks[..2],
            &prefs(None, SubtitlePreference::Language("ar".into()), false),
        );
        assert_eq!(plan.subtitle, None);

        // `und` is unknown, not a language that matches itself.
        let und = vec![audio(1, "aac", "und", 2), sub(2, "und", "Unknown")];
        let plan = resolve_preferences(
            &und,
            &prefs(
                Some("und"),
                SubtitlePreference::Language("und".into()),
                false,
            ),
        );
        assert_eq!(plan.audio, None);
        assert_eq!(plan.subtitle, Some(None));
        let plan = resolve_preferences(
            &und,
            &prefs(Some("en"), SubtitlePreference::Language("en".into()), false),
        );
        assert_eq!(plan.audio, None);
        assert_eq!(plan.subtitle, Some(None));
    }

    #[test]
    fn ties_are_first_in_list_never_last_wins() {
        let first = audio(1, "aac", "eng", 2);
        let second = audio(2, "aac", "eng", 2);
        let p = prefs(Some("en"), SubtitlePreference::Unset, false);
        assert_eq!(
            resolve_preferences(&[first.clone(), second.clone()], &p).audio,
            Some(Some(1))
        );
        // List order decides, not id order: reversed list picks
        // the new first entry.
        assert_eq!(
            resolve_preferences(&[second, first], &p).audio,
            Some(Some(2))
        );
    }

    #[test]
    fn audio_quality_tiebreak_channels_then_codec_then_default() {
        let p = prefs(Some("en"), SubtitlePreference::Unset, false);
        // P1-4 tie probe: TrueHD 8ch beats AAC 2ch in any order.
        let hd = audio(1, "truehd", "eng", 8);
        let aac = audio(2, "aac", "eng", 2);
        assert_eq!(
            resolve_preferences(&[hd.clone(), aac.clone()], &p).audio,
            Some(Some(1))
        );
        assert_eq!(resolve_preferences(&[aac, hd], &p).audio, Some(Some(1)));
        // Same channels: lossless codec beats lossy.
        let flac = audio(1, "flac", "eng", 6);
        let aac6 = audio(2, "aac", "eng", 6);
        assert_eq!(resolve_preferences(&[aac6, flac], &p).audio, Some(Some(1)));
        // More channels beats a better codec at fewer channels.
        let stereo_hd = audio(1, "truehd", "eng", 2);
        let surround_aac = audio(2, "aac", "eng", 6);
        assert_eq!(
            resolve_preferences(&[stereo_hd, surround_aac], &p).audio,
            Some(Some(2))
        );
        // Default flag breaks an otherwise exact tie, but does
        // not outrank quality.
        let plain = audio(1, "aac", "eng", 2);
        let mut default = audio(2, "aac", "eng", 2);
        default.is_default = true;
        assert_eq!(
            resolve_preferences(&[plain, default.clone()], &p).audio,
            Some(Some(2))
        );
        let hd = audio(3, "truehd", "eng", 8);
        assert_eq!(resolve_preferences(&[default, hd], &p).audio, Some(Some(3)));
        // Exact language variant still outranks quality.
        let variant = audio(1, "aac", "es-419", 2);
        let other = audio(2, "truehd", "es-es", 8);
        let p = prefs(Some("es-419"), SubtitlePreference::Unset, false);
        assert_eq!(
            resolve_preferences(&[other, variant], &p).audio,
            Some(Some(1))
        );
    }

    #[test]
    fn subtitle_kind_rank_full_then_sdh_then_forced() {
        let p = prefs(None, SubtitlePreference::Language("en".into()), false);
        let sdh = sub(3, "eng", "English SDH");
        let full = sub(4, "eng", "English");
        // P1-4 probe: SDH won by list order alone when reversed.
        assert_eq!(
            resolve_preferences(&[sdh.clone(), full.clone()], &p).subtitle,
            Some(Some(4))
        );
        assert_eq!(
            resolve_preferences(&[full, sdh.clone()], &p).subtitle,
            Some(Some(4))
        );
        // SDH is demoted, not excluded: alone it still matches,
        // and a full SDH track beats a forced-only track.
        assert_eq!(
            resolve_preferences(std::slice::from_ref(&sdh), &p).subtitle,
            Some(Some(3))
        );
        assert_eq!(
            resolve_preferences(&[forced_sub(5, "eng"), sdh], &p).subtitle,
            Some(Some(3))
        );
        // P2-7: full beats forced for a preferred language in
        // any order; forced alone still satisfies the language.
        let full = sub(4, "eng", "English");
        assert_eq!(
            resolve_preferences(&[forced_sub(5, "eng"), full.clone()], &p).subtitle,
            Some(Some(4))
        );
        assert_eq!(
            resolve_preferences(&[full, forced_sub(5, "eng")], &p).subtitle,
            Some(Some(4))
        );
        assert_eq!(
            resolve_preferences(&[forced_sub(5, "eng")], &p).subtitle,
            Some(Some(5))
        );
        // Title-only SDH/forced markers count when flags absent.
        let titled_forced = sub(5, "eng", "English Forced");
        let full = sub(4, "eng", "English");
        assert_eq!(
            resolve_preferences(&[titled_forced, full], &p).subtitle,
            Some(Some(4))
        );
    }

    #[test]
    fn prefer_sdh_promotes_sdh_over_full_and_default_demotes_it() {
        assert!(!TrackPreferences::default().prefer_sdh);
        let sdh = sub(3, "eng", "English SDH");
        // Full track also wins every later tie-break (codec tier
        // and default flag), so only the SDH kind rank can flip it.
        let mut full = track(4, TrackKind::Subtitle, "ass", "eng").with_title(Some("English"));
        full.is_default = true;
        let demoted = prefs(None, SubtitlePreference::Language("en".into()), false);
        assert_eq!(
            resolve_preferences(&[sdh.clone(), full.clone()], &demoted).subtitle,
            Some(Some(4))
        );
        let preferred = TrackPreferences {
            prefer_sdh: true,
            ..demoted.clone()
        };
        assert_eq!(
            resolve_preferences(&[full.clone(), sdh.clone()], &preferred).subtitle,
            Some(Some(3))
        );
        assert_eq!(
            resolve_preferences(&[sdh.clone(), full.clone()], &preferred).subtitle,
            Some(Some(3))
        );
        // Neither kind is excluded by the preference: whichever
        // exists alone still satisfies the language.
        assert_eq!(
            resolve_preferences(std::slice::from_ref(&sdh), &demoted).subtitle,
            Some(Some(3))
        );
        assert_eq!(
            resolve_preferences(std::slice::from_ref(&full), &preferred).subtitle,
            Some(Some(4))
        );
        // Exact language variant still outranks the SDH
        // preference: es-419 full beats es-es SDH for es-419.
        let variant_full = sub(5, "es-419", "Spanish (Latin America)");
        let other_sdh = sub(6, "es-es", "Spanish SDH");
        let p = TrackPreferences {
            prefer_sdh: true,
            ..prefs(None, SubtitlePreference::Language("es-419".into()), false)
        };
        assert_eq!(
            resolve_preferences(&[other_sdh, variant_full], &p).subtitle,
            Some(Some(5))
        );
        // Commentary SDH is still commentary: never auto-picked,
        // even when SDH is preferred.
        let commentary_sdh = sub(7, "eng", "English SDH commentary");
        assert_eq!(
            resolve_preferences(&[commentary_sdh.clone(), full], &preferred).subtitle,
            Some(Some(4))
        );
        assert_eq!(
            resolve_preferences(&[commentary_sdh], &preferred).subtitle,
            Some(None)
        );
    }

    #[test]
    fn prefer_sdh_leaves_forced_rank_and_audio_keying_unchanged() {
        // Under an explicit language, forced tracks keep their
        // rank below full/SDH and forced+SDH stays below forced,
        // whichever way prefer_sdh points.
        let mut forced_sdh = sub(6, "eng", "English Forced SDH");
        forced_sdh.forced = true;
        for prefer_sdh in [false, true] {
            let p = TrackPreferences {
                prefer_sdh,
                ..prefs(None, SubtitlePreference::Language("en".into()), true)
            };
            assert_eq!(
                resolve_preferences(&[forced_sdh.clone(), forced_sub(5, "eng")], &p).subtitle,
                Some(Some(5)),
                "prefer_sdh={prefer_sdh}"
            );
            assert_eq!(
                resolve_preferences(&[forced_sub(5, "eng"), sub(3, "eng", "English SDH")], &p)
                    .subtitle,
                Some(Some(3)),
                "prefer_sdh={prefer_sdh}"
            );
        }
        // Off/Unset forced path: still keyed to the chosen audio
        // language, non-SDH forced still above forced+SDH, and
        // the audio pick itself is untouched by prefer_sdh.
        let tracks = vec![
            audio(1, "aac", "eng", 2),
            audio(2, "aac", "spa", 2),
            forced_sdh,
            forced_sub(5, "eng"),
            forced_sub(7, "spa"),
        ];
        for subtitle in [SubtitlePreference::Off, SubtitlePreference::Unset] {
            let p = TrackPreferences {
                prefer_sdh: true,
                ..prefs(Some("en"), subtitle, true)
            };
            let plan = resolve_preferences(&tracks, &p);
            assert_eq!(plan.audio, Some(Some(1)));
            assert_eq!(plan.subtitle, Some(Some(5)));
        }
    }

    #[test]
    fn sdh_hoh_and_hearing_titles_rank_as_sdh() {
        // Embedded-title parity with external ranking: HOH /
        // hard-of-hearing tracks are SDH, so they demote below
        // full by default and promote under prefer_sdh.
        for title in [
            "English HOH",
            "English (Hard of Hearing)",
            "English Hearing",
        ] {
            let sdh = sub(3, "eng", title);
            assert!(sdh.is_sdh_like(), "{title}");
            let full = sub(4, "eng", "English");
            let demoted = prefs(None, SubtitlePreference::Language("en".into()), false);
            assert_eq!(
                resolve_preferences(&[sdh.clone(), full.clone()], &demoted).subtitle,
                Some(Some(4)),
                "{title}"
            );
            let preferred = TrackPreferences {
                prefer_sdh: true,
                ..demoted
            };
            assert_eq!(
                resolve_preferences(&[full, sdh], &preferred).subtitle,
                Some(Some(3)),
                "{title}"
            );
        }
        // A title merely containing the letters is not SDH.
        assert!(!sub(3, "eng", "English Chicago").is_sdh_like());
    }

    #[test]
    fn commentary_is_never_auto_picked_and_directors_cut_is_not_commentary() {
        // "Director's Cut" is the main feature, not commentary:
        // it must not eat a commentary penalty/exclusion.
        let cut = audio(1, "truehd", "eng", 8).with_title(Some("Director's Cut"));
        let plain = audio(2, "aac", "eng", 2);
        assert!(!cut.is_commentary_like());
        let p = prefs(Some("en"), SubtitlePreference::Unset, false);
        assert_eq!(resolve_preferences(&[plain, cut], &p).audio, Some(Some(1)));

        // A commentary track in the preferred language does not
        // satisfy the preference; audio is left to the engine
        // and subtitles go off rather than showing commentary.
        let commentary = audio(1, "aac", "eng", 2).with_title(Some("Director commentary"));
        let main_es = audio(2, "aac", "spa", 2);
        let plan = resolve_preferences(&[commentary, main_es], &p);
        assert_eq!(plan.audio, None);
        let p = prefs(None, SubtitlePreference::Language("en".into()), false);
        let commentary_sub = sub(3, "eng", "English Commentary");
        assert_eq!(
            resolve_preferences(&[commentary_sub], &p).subtitle,
            Some(None)
        );
    }

    #[test]
    fn forced_keyed_to_chosen_audio_language_under_off_and_unset() {
        // P2-7 probe: audio=en, forced es listed before forced
        // en. Unset picked Spanish; Off picked nothing.
        let tracks = vec![
            audio(1, "aac", "eng", 2),
            audio(2, "aac", "spa", 2),
            forced_sub(5, "spa"),
            forced_sub(6, "eng"),
        ];
        for subtitle in [SubtitlePreference::Off, SubtitlePreference::Unset] {
            let plan = resolve_preferences(&tracks, &prefs(Some("en"), subtitle, true));
            assert_eq!(plan.audio, Some(Some(1)));
            assert_eq!(plan.subtitle, Some(Some(6)));
        }
        // Forced disabled under Off: really off.
        let plan = resolve_preferences(&tracks, &prefs(Some("en"), SubtitlePreference::Off, false));
        assert_eq!(plan.subtitle, Some(None));
        // No forced track in the audio language: Off stays off,
        // Unset leaves the engine/automatic choice alone.
        let tracks = vec![audio(1, "aac", "eng", 2), forced_sub(5, "spa")];
        let plan = resolve_preferences(&tracks, &prefs(Some("en"), SubtitlePreference::Off, true));
        assert_eq!(plan.subtitle, Some(None));
        let plan =
            resolve_preferences(&tracks, &prefs(Some("en"), SubtitlePreference::Unset, true));
        assert_eq!(plan.subtitle, None);
    }

    #[test]
    fn forced_follows_engine_selected_audio_without_audio_preference() {
        // No audio preference: the engine-selected audio's
        // language keys the forced pick.
        let mut selected_es = audio(2, "aac", "spa", 2);
        selected_es.selected = true;
        let tracks = vec![
            audio(1, "aac", "eng", 2),
            selected_es,
            forced_sub(5, "eng"),
            forced_sub(6, "spa"),
        ];
        let plan = resolve_preferences(&tracks, &prefs(None, SubtitlePreference::Unset, true));
        assert_eq!(plan.audio, None);
        assert_eq!(plan.subtitle, Some(Some(6)));

        // Audio preference with no match: engine-selected audio
        // still keys forced (that is what will actually play).
        let plan = resolve_preferences(&tracks, &prefs(Some("ja"), SubtitlePreference::Off, true));
        assert_eq!(plan.audio, None);
        assert_eq!(plan.subtitle, Some(Some(6)));

        // No audio track/language known: forced language cannot
        // be verified, so nothing is auto-picked under Unset.
        let tracks = vec![forced_sub(5, "eng")];
        let plan = resolve_preferences(&tracks, &prefs(None, SubtitlePreference::Unset, true));
        assert_eq!(plan.subtitle, None);
    }

    #[test]
    fn sanitize_strips_bidi_overrides_isolates_and_marks_from_labels() {
        // I-2: bidi embedding/override (U+202A–202E), isolates
        // (U+2066–2069), LRM/RLM (U+200E/200F) and ALM (U+061C)
        // are Cf, not Cc, so `is_control` let them through into
        // labels. Every one must be stripped from title, lang
        // and codec alike.
        let hostile: String = [
            '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2066}', '\u{2067}',
            '\u{2068}', '\u{2069}', '\u{200e}', '\u{200f}', '\u{061c}',
        ]
        .into_iter()
        .collect();
        let track = TrackInfo::new(1, TrackKind::Subtitle, &format!("sub{hostile}rip"))
            .with_lang(Some(&format!("en{hostile}")))
            .with_title(Some(&format!("Safe{hostile}exe.gpj")));
        assert_eq!(track.codec, "subrip");
        assert_eq!(track.lang.as_deref(), Some("en"));
        assert_eq!(track.title.as_deref(), Some("Safeexe.gpj"));
        assert!(!track.label().chars().any(|c| hostile.contains(c)));

        // ZWNJ/ZWJ are legitimate joining controls (Persian,
        // Indic scripts) and must survive sanitization.
        let joined = TrackInfo::new(2, TrackKind::Subtitle, "subrip")
            .with_title(Some("a\u{200c}b\u{200d}c"));
        assert_eq!(joined.title.as_deref(), Some("a\u{200c}b\u{200d}c"));
    }

    #[test]
    fn normalize_lang_mirrors_core_canonical_table() {
        // I-5/P2-8: every ISO 639-2 alias lighthouse-core's
        // `canonical_language_tag` maps (57 primaries, incl.
        // bibliographic variants) must canonicalize identically
        // here, or preference matching silently misses tracks
        // stream ranking promised.
        let aliases = [
            ("eng", "en"),
            ("ara", "ar"),
            ("spa", "es"),
            ("fra", "fr"),
            ("fre", "fr"),
            ("deu", "de"),
            ("ger", "de"),
            ("ita", "it"),
            ("por", "pt"),
            ("rus", "ru"),
            ("jpn", "ja"),
            ("kor", "ko"),
            ("zho", "zh"),
            ("chi", "zh"),
            ("hin", "hi"),
            ("tur", "tr"),
            ("nld", "nl"),
            ("dut", "nl"),
            ("pol", "pl"),
            ("swe", "sv"),
            ("dan", "da"),
            ("nor", "no"),
            ("fin", "fi"),
            ("fas", "fa"),
            ("per", "fa"),
            ("urd", "ur"),
            ("ben", "bn"),
            ("tam", "ta"),
            ("tel", "te"),
            ("mar", "mr"),
            ("ukr", "uk"),
            ("ces", "cs"),
            ("cze", "cs"),
            ("ell", "el"),
            ("gre", "el"),
            ("heb", "he"),
            ("ind", "id"),
            ("msa", "ms"),
            ("may", "ms"),
            ("vie", "vi"),
            ("tha", "th"),
            ("aze", "az"),
            ("kat", "ka"),
            ("geo", "ka"),
            ("hye", "hy"),
            ("arm", "hy"),
            ("eus", "eu"),
            ("baq", "eu"),
            ("glg", "gl"),
            ("cat", "ca"),
            ("hrv", "hr"),
            ("srp", "sr"),
            ("bul", "bg"),
            ("mkd", "mk"),
            ("mac", "mk"),
            ("slk", "sk"),
            ("slo", "sk"),
            ("slv", "sl"),
            ("lit", "lt"),
            ("lav", "lv"),
            ("est", "et"),
            ("hun", "hu"),
            ("ron", "ro"),
            ("rum", "ro"),
            ("isl", "is"),
            ("ice", "is"),
            ("gle", "ga"),
            ("cym", "cy"),
            ("wel", "cy"),
            ("bel", "be"),
            ("pus", "ps"),
            ("snd", "sd"),
            ("kur", "ku"),
        ];
        for (alias, canonical) in aliases {
            assert_eq!(normalize_lang(alias), canonical, "alias {alias}");
            // The 639-1 form is already canonical.
            assert_eq!(normalize_lang(canonical), canonical);
        }
        // Variant subtags survive canonicalization (script and
        // region), case/underscore-insensitively.
        assert_eq!(normalize_lang("fas-IR"), "fa-ir");
        assert_eq!(normalize_lang("HEB_IL"), "he-il");
        assert_eq!(normalize_lang("zho-Hant"), "zh-hant");
        assert_eq!(normalize_lang("chi-Hans"), "zh-hans");
        assert_eq!(normalize_lang("zho-TW"), "zh-tw");

        // The promised matching actually happens: an explicit
        // fa/he preference picks the fas/heb track instead of
        // turning subtitles off, and zh-Hant prefers the exact
        // script variant over zh-Hans.
        for (pref, track_lang) in [("fa", "fas"), ("he", "heb"), ("uk", "ukr"), ("th", "tha")] {
            let tracks = vec![sub(3, track_lang, "Subs"), sub(4, "spa", "Spanish")];
            let plan = resolve_preferences(
                &tracks,
                &prefs(None, SubtitlePreference::Language(pref.into()), false),
            );
            assert_eq!(plan.subtitle, Some(Some(3)), "pref {pref}");
        }
        let tracks = vec![
            sub(3, "zho-Hans", "Simplified"),
            sub(4, "chi-Hant", "Traditional"),
        ];
        let plan = resolve_preferences(
            &tracks,
            &prefs(None, SubtitlePreference::Language("zh-Hant".into()), false),
        );
        assert_eq!(plan.subtitle, Some(Some(4)));
    }
}
