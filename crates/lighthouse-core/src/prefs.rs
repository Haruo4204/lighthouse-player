//! Typed persistent-preference model (BACKLOG #5).
//!
//! One versioned [`Preferences`] value is the whole user-settings
//! domain: audio and subtitle language choices as **separate**
//! preferences (changing one never resets the other — SPI-07),
//! appearance, playback (autoplay, volume/mute/speed intent),
//! performance, and privacy. This crate does no I/O: the app/db
//! layers store the serialized value under
//! [`PREFERENCES_SETTINGS_KEY`] in `app_settings` and execute the
//! [`ErasureIntent`]s this module describes; nothing here deletes
//! anything itself.
//!
//! The save journey is core semantics, app execution (SET-1):
//! [`Preferences::load_stored_value`] classifies the stored blob
//! as absent / loaded / quarantined, and
//! [`Preferences::plan_save`] says what a save may do. A blob
//! this build cannot read (corrupt, or a newer `version`) is
//! never silently overwritten with defaults: the session runs on
//! defaults, the raw blob is carried verbatim in the quarantine,
//! and the save plan requires copying it to
//! [`PREFERENCES_QUARANTINE_SETTINGS_KEY`] before the
//! `preferences` key may be replaced.
//!
//! Admission still rules at the UI layer (a row is shown only when
//! both positions do something in that build). This module is the
//! persistence vocabulary those rows bind to, so a preference can be
//! stored, migrated, and validated before its control ships — and a
//! stored value is never silently dropped just because a build has
//! no row for it yet.
//!
//! # Shape and versioning
//!
//! Serialized as one JSON object with a `version` field and one
//! object per section, e.g.
//! `{"version":1,"languages":{"audio":"ja","subtitles":{"preferred":"en"}},…}`.
//! Missing sections/fields take defaults, so a partial blob from an
//! older build of this schema still loads. A blob whose `version`
//! is newer than [`PREFERENCES_VERSION`] is **rejected** on
//! deserialize rather than loaded-and-resaved with unknown fields
//! stripped: downgrading must not destroy a newer build's settings.
//!
//! Forward compatibility within a version (CORE-2) is explicit,
//! never silent in either direction:
//!
//! - The blob must be a JSON **object**; the positional seq form
//!   serde would otherwise accept is rejected.
//! - An unknown **top-level** key is rejected. That makes the
//!   legacy flat blob (and a typo'd section name) an error instead
//!   of a silent reset to defaults, and a genuinely new section
//!   must bump `version` so older builds refuse it whole.
//! - An unknown field **inside** a known section is preserved
//!   verbatim (bounded: see `MAX_PRESERVED_*`) and written back on
//!   resave, so a same-version newer minor field survives a
//!   load+save cycle on an older build.
//! - An unknown **enum variant** (`theme:"light"` from a newer
//!   build) falls back to that field's default only — sibling
//!   settings still load — and the original variant is preserved
//!   on resave until the user actually changes that field.
//!   Superseding is stateful (SET-2): once a change away from the
//!   fallback is observed (at serialize /
//!   [`Preferences::preserved_fields`], or immediately via the
//!   `set_*` setters), changing back to the fallback persists the
//!   fallback — the preserved variant never resurrects.
//!
//! The pre-schema flat blob (the old app `Settings`: top-level
//! `compact_sidebar`, `hardware_decoding`, `subtitles_by_default`,
//! …) is a different shape and must go through
//! [`LegacyPreferences`] + [`Preferences::migrate_legacy`], which
//! maps every old key to its typed home and reports what it could
//! not carry over instead of dropping it silently.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU8, Ordering};

use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::playback::{LanguageTag, QualityCap, SubtitlePreference, TrackLanguagePreferences};
use crate::{ValidationError, ValidationResult};

/// `app_settings` key the serialized [`Preferences`] value lives
/// under. Distinct from the legacy flat blob's `settings` key so a
/// migration can read the old value, write this one, and only then
/// delete the old key — a crash mid-migration loses nothing.
pub const PREFERENCES_SETTINGS_KEY: &str = "preferences";

/// `app_settings` key a stored [`Preferences`] blob this build
/// could not read is copied to — verbatim, before any save may
/// overwrite [`PREFERENCES_SETTINGS_KEY`] (SET-1 quarantine).
/// Distinct from both the live and legacy keys so a quarantined
/// blob survives until a build that understands it (or the user)
/// recovers it; nothing here ever deletes it implicitly.
pub const PREFERENCES_QUARANTINE_SETTINGS_KEY: &str = "preferences.quarantine";

/// Current [`Preferences`] schema version. Bump only for a shape
/// change that defaults/aliases cannot absorb.
pub const PREFERENCES_VERSION: u32 = 1;

// ---------------------------------------------------------------------------
// Languages: audio and subtitles are separate preferences
// ---------------------------------------------------------------------------

/// Audio-language and subtitle-language choices, stored side by
/// side but edited independently: [`Preferences::with_audio_language`]
/// never touches `subtitles` and vice versa. (The ecosystem bug
/// this guards against is the preferred audio language flipping
/// when subtitles load — SPI-07.)
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LanguagePreferences {
    /// Preferred audio language; `None` = engine/addon default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio: Option<LanguageTag>,
    /// Subtitle choice. `Off` is a real choice, distinct from
    /// `Automatic` (see [`SubtitlePreference`]).
    pub subtitles: SubtitlePreference,
    /// Prefer forced-narrative subtitle tracks (signs/foreign
    /// dialogue only) when the subtitle choice would otherwise
    /// show none. Only meaningful alongside `Automatic`/`Off`;
    /// an explicit preferred language always wins.
    #[serde(default = "default_true")]
    pub prefer_forced_subtitles: bool,
    /// Prefer SDH/HI/CC subtitles over full subtitles in the
    /// preferred language (embedded track ranking and external
    /// subtitle ranking alike). `false` demotes SDH below full;
    /// neither position excludes the other kind. A manual SDH
    /// pick persists here so the preference survives relaunch —
    /// before this field existed the app hardcoded
    /// `prefer_sdh: false` and a manual SDH choice was silently
    /// forgotten next session. Skipped when false so stored
    /// blobs from before the field stay byte-stable.
    #[serde(default, skip_serializing_if = "is_false")]
    pub prefer_sdh_subtitles: bool,
}

fn default_true() -> bool {
    true
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Default for LanguagePreferences {
    fn default() -> Self {
        Self {
            audio: None,
            subtitles: SubtitlePreference::default(),
            // Matches the serde default: forced subtitles on
            // unless the user turned them off.
            prefer_forced_subtitles: true,
            prefer_sdh_subtitles: false,
        }
    }
}

impl LanguagePreferences {
    /// The pair as the track-selection unit the player/ranking
    /// layers already consume.
    pub fn track_preferences(&self) -> TrackLanguagePreferences {
        TrackLanguagePreferences {
            audio: self.audio.clone(),
            subtitles: self.subtitles.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Appearance
// ---------------------------------------------------------------------------

/// Colour-scheme preference. Lighthouse ships a dark theme;
/// `System` follows the OS where the platform reports one. There
/// is deliberately no `Light` variant until a light theme exists —
/// a stored value must never promise a look no build can render.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreference {
    /// Follow the operating system's appearance.
    System,
    /// Always the dark Chez Haruo theme.
    #[default]
    Dark,
}

/// UI scale as a percentage of the design size (100 = as designed).
/// Bounded so a corrupt or hand-edited blob cannot render the app
/// unusably tiny or huge; out-of-bounds values are rejected on
/// deserialize, like the other validated value types in this crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u16", into = "u16")]
pub struct UiScalePercent(u16);

impl UiScalePercent {
    /// Smallest accepted scale.
    pub const MIN: u16 = 75;
    /// Largest accepted scale.
    pub const MAX: u16 = 150;
    /// As-designed scale.
    pub const DEFAULT: Self = Self(100);

    /// Creates a scale, rejecting values outside
    /// [`MIN`](Self::MIN)..=[`MAX`](Self::MAX).
    pub fn new(percent: u16) -> ValidationResult<Self> {
        if !(Self::MIN..=Self::MAX).contains(&percent) {
            return Err(ValidationError::OutOfRange {
                field: "ui_scale_percent",
                value: percent.to_string(),
            });
        }
        Ok(Self(percent))
    }

    /// Creates a scale clamped into range — for restoring
    /// possibly-corrupt stored rows, where saturating beats
    /// refusing to start.
    pub fn clamped(percent: u32) -> Self {
        Self(percent.clamp(u32::from(Self::MIN), u32::from(Self::MAX)) as u16)
    }

    /// The percentage, e.g. `100`.
    pub fn percent(self) -> u16 {
        self.0
    }

    /// The scale as a multiplier, e.g. `1.0` / `1.25`.
    pub fn factor(self) -> f32 {
        f32::from(self.0) / 100.0
    }
}

impl Default for UiScalePercent {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl TryFrom<u16> for UiScalePercent {
    type Error = ValidationError;

    fn try_from(percent: u16) -> ValidationResult<Self> {
        Self::new(percent)
    }
}

impl From<UiScalePercent> for u16 {
    fn from(scale: UiScalePercent) -> Self {
        scale.0
    }
}

/// How the shell looks and moves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AppearancePreferences {
    /// Colour scheme.
    pub theme: ThemePreference,
    /// Icon-only navigation rail instead of labelled sidebar.
    pub compact_sidebar: bool,
    /// Disable section/hover/shimmer animation. Honoured
    /// immediately; navigation is never slowed by animation
    /// either way.
    pub reduce_motion: bool,
    /// UI scale.
    pub ui_scale: UiScalePercent,
}

// ---------------------------------------------------------------------------
// Playback + performance
// ---------------------------------------------------------------------------

/// Playback volume as a percentage (0–100, the player's volume
/// scale). Bounded like [`UiScalePercent`]: out-of-range stored
/// values reject the blob instead of being silently clamped, so
/// a corrupt value is quarantined, not reinterpreted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u16", into = "u16")]
pub struct VolumePercent(u16);

impl VolumePercent {
    /// Silent.
    pub const MIN: u16 = 0;
    /// Full volume.
    pub const MAX: u16 = 100;
    /// Shipped default: full volume.
    pub const DEFAULT: Self = Self(100);

    /// Creates a volume, rejecting values above [`MAX`](Self::MAX).
    pub fn new(percent: u16) -> ValidationResult<Self> {
        if percent > Self::MAX {
            return Err(ValidationError::OutOfRange {
                field: "volume",
                value: percent.to_string(),
            });
        }
        Ok(Self(percent))
    }

    /// Creates a volume clamped into range — for restoring
    /// possibly-corrupt runtime intent, where saturating beats
    /// refusing to play. Stored blobs use [`new`](Self::new).
    pub fn clamped(percent: u32) -> Self {
        Self(percent.min(u32::from(Self::MAX)) as u16)
    }

    /// The percentage, e.g. `80`.
    pub fn percent(self) -> u16 {
        self.0
    }
}

impl Default for VolumePercent {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl TryFrom<u16> for VolumePercent {
    type Error = ValidationError;

    fn try_from(percent: u16) -> ValidationResult<Self> {
        Self::new(percent)
    }
}

impl From<VolumePercent> for u16 {
    fn from(volume: VolumePercent) -> Self {
        volume.0
    }
}

/// Playback speed multiplier, stored as milliunits (1000 = 1×)
/// so equality/hashing/round-tripping are exact. Bounds match
/// the player's speed range (0.25×–4×); a stored multiplier is
/// quantized to the nearest 0.001×.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct PlaybackSpeed(u16);

impl PlaybackSpeed {
    /// Slowest accepted multiplier.
    pub const MIN_MULTIPLIER: f64 = 0.25;
    /// Fastest accepted multiplier.
    pub const MAX_MULTIPLIER: f64 = 4.0;
    /// Normal speed.
    pub const DEFAULT: Self = Self(1000);

    /// Creates a speed from a multiplier, rejecting non-finite
    /// or out-of-range values.
    pub fn from_multiplier(multiplier: f64) -> ValidationResult<Self> {
        if !multiplier.is_finite()
            || !(Self::MIN_MULTIPLIER..=Self::MAX_MULTIPLIER).contains(&multiplier)
        {
            return Err(ValidationError::OutOfRange {
                field: "speed",
                value: multiplier.to_string(),
            });
        }
        Ok(Self((multiplier * 1000.0).round() as u16))
    }

    /// Creates a speed clamped into range (non-finite input
    /// falls back to 1×) — for runtime intent, not stored blobs.
    pub fn clamped(multiplier: f64) -> Self {
        if multiplier.is_finite() {
            Self::from_multiplier(multiplier.clamp(Self::MIN_MULTIPLIER, Self::MAX_MULTIPLIER))
                .unwrap_or(Self::DEFAULT)
        } else {
            Self::DEFAULT
        }
    }

    /// The multiplier, e.g. `1.25`.
    pub fn multiplier(self) -> f64 {
        f64::from(self.0) / 1000.0
    }

    /// The multiplier in milliunits, e.g. `1250` for 1.25×.
    pub fn milliunits(self) -> u16 {
        self.0
    }
}

impl Default for PlaybackSpeed {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl TryFrom<f64> for PlaybackSpeed {
    type Error = ValidationError;

    fn try_from(multiplier: f64) -> ValidationResult<Self> {
        Self::from_multiplier(multiplier)
    }
}

impl From<PlaybackSpeed> for f64 {
    fn from(speed: PlaybackSpeed) -> Self {
        speed.multiplier()
    }
}

/// Behaviour at the edges of playback itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlaybackPreferences {
    /// Start the next episode automatically when one finishes.
    pub autoplay_next_episode: bool,
    /// Resume titles where they were left off (subject to the
    /// resume/finished thresholds in `playback`).
    pub resume_where_left_off: bool,
    /// Ceiling on stream resolution height when ranking
    /// candidates; unknown heights are never filtered out
    /// (see [`QualityCap::allows_height`]).
    pub quality_cap: QualityCap,
    /// Volume intent (percent). Kept even while `muted`: it is
    /// the unmute restore target, so mute never destroys it.
    pub volume: VolumePercent,
    /// Mute intent, distinct from `volume == 0`.
    pub muted: bool,
    /// Playback speed intent (multiplier).
    pub speed: PlaybackSpeed,
}

impl Default for PlaybackPreferences {
    fn default() -> Self {
        Self {
            autoplay_next_episode: true,
            resume_where_left_off: true,
            quality_cap: QualityCap::Unlimited,
            volume: VolumePercent::DEFAULT,
            muted: false,
            speed: PlaybackSpeed::DEFAULT,
        }
    }
}

impl PlaybackPreferences {
    /// Stored volume as a percentage (0–100).
    pub fn volume_percent(&self) -> u16 {
        self.volume.percent()
    }

    /// Sets the volume percentage, rejecting values above 100
    /// and leaving the previous value untouched on error.
    pub fn set_volume_percent(&mut self, percent: u16) -> ValidationResult<()> {
        self.volume = VolumePercent::new(percent)?;
        Ok(())
    }

    /// Stored speed as a multiplier (0.25–4.0).
    pub fn speed_multiplier(&self) -> f64 {
        self.speed.multiplier()
    }

    /// Sets the speed multiplier, rejecting non-finite or
    /// out-of-range values and leaving the previous value
    /// untouched on error.
    pub fn set_speed_multiplier(&mut self, multiplier: f64) -> ValidationResult<()> {
        self.speed = PlaybackSpeed::from_multiplier(multiplier)?;
        Ok(())
    }
}

/// Hardware-decoding policy. A preference, not a promise: the
/// player verifies what the engine actually did (`hwdec-current`)
/// and names silent software fallback rather than claiming the
/// requested mode happened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HardwareDecoding {
    /// Let the engine choose (`auto-safe`): hardware when it is
    /// known-good for the stream, software otherwise.
    #[default]
    Auto,
    /// Always decode in software (`hwdec=no`). The escape hatch
    /// for broken drivers.
    Off,
}

/// Image/metadata cache budget in mebibytes. `0` disables the
/// cache outright (distinct from "small"); the default matches
/// the image cache's shipped 256 MiB budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct CacheLimitMb(u32);

impl CacheLimitMb {
    /// Largest accepted budget (8 GiB); beyond that the cache is
    /// effectively unbounded and the value is probably corrupt.
    pub const MAX: u32 = 8192;
    /// Shipped default budget.
    pub const DEFAULT: Self = Self(256);

    /// Creates a budget, rejecting values above [`MAX`](Self::MAX).
    /// `0` is accepted and means "cache disabled".
    pub fn new(megabytes: u32) -> ValidationResult<Self> {
        if megabytes > Self::MAX {
            return Err(ValidationError::OutOfRange {
                field: "cache_limit_mb",
                value: megabytes.to_string(),
            });
        }
        Ok(Self(megabytes))
    }

    /// The budget in mebibytes.
    pub fn megabytes(self) -> u32 {
        self.0
    }

    /// The budget in bytes, for cache constructors.
    pub fn bytes(self) -> u64 {
        u64::from(self.0) * 1024 * 1024
    }

    /// `true` when caching is disabled entirely.
    pub fn is_disabled(self) -> bool {
        self.0 == 0
    }
}

impl Default for CacheLimitMb {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl TryFrom<u32> for CacheLimitMb {
    type Error = ValidationError;

    fn try_from(megabytes: u32) -> ValidationResult<Self> {
        Self::new(megabytes)
    }
}

impl From<CacheLimitMb> for u32 {
    fn from(limit: CacheLimitMb) -> Self {
        limit.0
    }
}

/// How much work the machine is asked to do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PerformancePreferences {
    /// Hardware-decoding policy.
    pub hardware_decoding: HardwareDecoding,
    /// On-disk image/metadata cache budget.
    pub cache_limit: CacheLimitMb,
}

// ---------------------------------------------------------------------------
// Privacy: standing choices + erasure intents
// ---------------------------------------------------------------------------

/// Standing privacy choices. Erasure itself is not a preference —
/// it is an action, modelled as [`ErasureIntent`] below; the one
/// bridge is `clear_history_on_exit`, which the app turns into an
/// intent at shutdown via [`PrivacyPreferences::on_exit_intent`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PrivacyPreferences {
    /// Send anonymous diagnostics. Opt-in only: defaults off,
    /// and no build may treat absence of the key as consent.
    pub anonymous_diagnostics: bool,
    /// Erase watch/search history when the app exits. Does not
    /// touch library, preferences, caches, or addon tokens.
    pub clear_history_on_exit: bool,
}

impl PrivacyPreferences {
    /// The erasure to perform at shutdown, if any.
    pub fn on_exit_intent(&self) -> Option<ErasureIntent> {
        self.clear_history_on_exit.then(ErasureIntent::history)
    }
}

/// One class of stored data an erasure can target. Each variant is
/// independently erasable: clearing the cache must not log the
/// user out of addons, and erasing tokens must not delete the
/// library or preferences.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErasureTarget {
    /// Addon configuration tokens/secrets (the token segment of
    /// configurable-addon URLs and any stored credentials).
    /// Erasing these leaves the extensions installed but
    /// unconfigured; it never touches preferences or library.
    AddonTokens,
    /// Watch history and playback progress (Continue Watching,
    /// Next Up inputs, statistics inputs).
    WatchHistory,
    /// Past search queries.
    SearchHistory,
    /// Cached addon catalog/meta/stream responses.
    CachedMetadata,
    /// Cached poster/backdrop artwork files.
    ImageCache,
}

impl ErasureTarget {
    /// Every target, in safe execution order (see
    /// [`ErasureIntent::plan`]).
    pub const ALL: [Self; 5] = [
        Self::AddonTokens,
        Self::WatchHistory,
        Self::SearchHistory,
        Self::CachedMetadata,
        Self::ImageCache,
    ];

    /// Plain-language name for confirmation UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::AddonTokens => "addon sign-in tokens",
            Self::WatchHistory => "watch history",
            Self::SearchHistory => "search history",
            Self::CachedMetadata => "cached catalog data",
            Self::ImageCache => "cached artwork",
        }
    }
}

/// A requested erasure: a set of [`ErasureTarget`]s the app/db
/// layers must delete. Core describes the intent and its safe
/// execution order; it performs no deletion itself.
///
/// Intents are values, not commands already run: constructing one
/// deletes nothing, and an empty intent is a no-op the caller can
/// drop without special-casing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ErasureIntent {
    targets: BTreeSet<ErasureTarget>,
}

impl ErasureIntent {
    /// Erase nothing.
    pub fn none() -> Self {
        Self::default()
    }

    /// Erase exactly one class of data.
    pub fn only(target: ErasureTarget) -> Self {
        Self {
            targets: BTreeSet::from([target]),
        }
    }

    /// Watch + search history (the "clear history" action, and
    /// what `clear_history_on_exit` runs).
    pub fn history() -> Self {
        Self::from_targets([ErasureTarget::WatchHistory, ErasureTarget::SearchHistory])
    }

    /// All caches, nothing personal: metadata + artwork.
    pub fn cache() -> Self {
        Self::from_targets([ErasureTarget::CachedMetadata, ErasureTarget::ImageCache])
    }

    /// Addon tokens only (sign out of every configurable addon).
    pub fn tokens() -> Self {
        Self::only(ErasureTarget::AddonTokens)
    }

    /// Everything erasable. Preferences, library/favorites, and
    /// installed-extension records are *not* targets and survive;
    /// wiping those is an uninstall/reset, not an erasure intent.
    pub fn everything() -> Self {
        Self::from_targets(ErasureTarget::ALL)
    }

    /// Builds an intent from any collection of targets;
    /// duplicates collapse.
    pub fn from_targets(targets: impl IntoIterator<Item = ErasureTarget>) -> Self {
        Self {
            targets: targets.into_iter().collect(),
        }
    }

    /// The union of two intents (e.g. a manual cache clear plus
    /// the on-exit history clear).
    pub fn union(&self, other: &Self) -> Self {
        Self {
            targets: self.targets.union(&other.targets).copied().collect(),
        }
    }

    /// `true` when this intent erases nothing.
    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    /// `true` when `target` is in this intent.
    pub fn contains(&self, target: ErasureTarget) -> bool {
        self.targets.contains(&target)
    }

    /// Targets in safe execution order: tokens first (if the
    /// process dies mid-erasure, secrets are already gone), then
    /// history, then caches (purely derived data, safe to lose at
    /// any point and regenerated on demand). The executor runs
    /// the steps in this order and reports per-step success; a
    /// failed step must not silently skip the rest.
    pub fn plan(&self) -> Vec<ErasureTarget> {
        ErasureTarget::ALL
            .into_iter()
            .filter(|target| self.targets.contains(target))
            .collect()
    }

    /// `true` when the UI must ask before executing: anything
    /// that destroys user data or sign-ins (history, tokens).
    /// Cache-only clears are regenerable and need no prompt.
    pub fn confirmation_required(&self) -> bool {
        self.contains(ErasureTarget::AddonTokens)
            || self.contains(ErasureTarget::WatchHistory)
            || self.contains(ErasureTarget::SearchHistory)
    }
}

// ---------------------------------------------------------------------------
// The whole preference value
// ---------------------------------------------------------------------------

/// All persistent user preferences as one versioned, validated
/// value. Sections default independently, so `{}` (or a blob
/// missing whole sections) loads as [`Preferences::default`].
/// Unknown top-level keys reject; unknown fields inside a section
/// and unknown enum variants are preserved for resave — see the
/// module docs (CORE-2).
#[derive(Debug)]
pub struct Preferences {
    version: u32,
    /// Audio/subtitle language choices (separate preferences).
    pub languages: LanguagePreferences,
    /// Appearance.
    pub appearance: AppearancePreferences,
    /// Playback behaviour.
    pub playback: PlaybackPreferences,
    /// Performance.
    pub performance: PerformancePreferences,
    /// Privacy.
    pub privacy: PrivacyPreferences,
    /// Preserved unknown section fields / enum variants, keyed by
    /// `section.field` path. Written back verbatim on serialize.
    preserved: BTreeMap<String, PreservedValue>,
    /// Tombstones for preserved enum variants the user has
    /// superseded by changing the field away from its fallback
    /// (SET-2), one bit per enum path (see
    /// `preserved_superseded_bit`). Atomic because superseding
    /// is recorded at serialize/`preserved_fields` time, which
    /// only hold `&self`: the fields are public, so a direct
    /// assignment away from the fallback can only be observed
    /// then — and once observed it must stick even if the field
    /// later returns to the fallback. Bits are set only for
    /// paths present in `preserved`, so values without preserved
    /// variants keep plain value equality/hashing.
    superseded: AtomicU8,
}

impl Clone for Preferences {
    fn clone(&self) -> Self {
        Self {
            version: self.version,
            languages: self.languages.clone(),
            appearance: self.appearance,
            playback: self.playback,
            performance: self.performance,
            privacy: self.privacy,
            preserved: self.preserved.clone(),
            superseded: AtomicU8::new(self.superseded.load(Ordering::Relaxed)),
        }
    }
}

impl PartialEq for Preferences {
    fn eq(&self, other: &Self) -> bool {
        self.version == other.version
            && self.languages == other.languages
            && self.appearance == other.appearance
            && self.playback == other.playback
            && self.performance == other.performance
            && self.privacy == other.privacy
            && self.preserved == other.preserved
            && self.superseded.load(Ordering::Relaxed) == other.superseded.load(Ordering::Relaxed)
    }
}

impl Eq for Preferences {}

impl Hash for Preferences {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.version.hash(state);
        self.languages.hash(state);
        self.appearance.hash(state);
        self.playback.hash(state);
        self.performance.hash(state);
        self.privacy.hash(state);
        self.preserved.hash(state);
        self.superseded.load(Ordering::Relaxed).hash(state);
    }
}

/// Deepest nesting preserved from an unknown field. Beyond this
/// the blob is rejected, not carried: ignored content is bounded
/// like everything else stored.
const MAX_PRESERVED_DEPTH: usize = 16;
/// Longest single string preserved from an unknown field.
const MAX_PRESERVED_STRING_CHARS: usize = 4096;
/// Total preserved content budget (chars + nodes) across the blob.
const MAX_PRESERVED_TOTAL: usize = 8192;
/// Most entries in one preserved seq/map.
const MAX_PRESERVED_ENTRIES: usize = 256;

/// A JSON-shaped value this build does not understand, kept
/// verbatim for resave. Numbers keep their lexeme so equality,
/// hashing, and round-tripping are exact.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PreservedValue {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Seq(Vec<PreservedValue>),
    Map(Vec<(String, PreservedValue)>),
}

impl PreservedValue {
    fn size(&self) -> usize {
        match self {
            Self::Null | Self::Bool(_) => 1,
            Self::Number(n) => n.len(),
            Self::String(s) => s.chars().count(),
            Self::Seq(items) => 1 + items.iter().map(Self::size).sum::<usize>(),
            Self::Map(entries) => {
                1 + entries
                    .iter()
                    .map(|(k, v)| k.chars().count() + v.size())
                    .sum::<usize>()
            }
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(n) => n.parse().ok(),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(n) => n.parse::<f64>().ok().filter(|v| v.is_finite()),
            _ => None,
        }
    }
}

impl Serialize for PreservedValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Null => serializer.serialize_none(),
            Self::Bool(b) => serializer.serialize_bool(*b),
            Self::Number(n) => {
                if let Ok(i) = n.parse::<i64>() {
                    serializer.serialize_i64(i)
                } else if let Ok(u) = n.parse::<u64>() {
                    serializer.serialize_u64(u)
                } else if let Ok(f) = n.parse::<f64>() {
                    serializer.serialize_f64(f)
                } else {
                    Err(serde::ser::Error::custom("invalid preserved number"))
                }
            }
            Self::String(s) => serializer.serialize_str(s),
            Self::Seq(items) => items.serialize(serializer),
            Self::Map(entries) => {
                let mut map = serializer.serialize_map(Some(entries.len()))?;
                for (key, value) in entries {
                    map.serialize_entry(key, value)?;
                }
                map.end()
            }
        }
    }
}

fn deserialize_preserved<'de, D: Deserializer<'de>>(
    deserializer: D,
    depth: usize,
) -> Result<PreservedValue, D::Error> {
    if depth > MAX_PRESERVED_DEPTH {
        return Err(de::Error::custom("preferences value nested too deeply"));
    }
    struct PreservedVisitor(usize);

    impl<'de> Visitor<'de> for PreservedVisitor {
        type Value = PreservedValue;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("any JSON value")
        }

        fn visit_bool<E: de::Error>(self, v: bool) -> Result<PreservedValue, E> {
            Ok(PreservedValue::Bool(v))
        }
        fn visit_i64<E: de::Error>(self, v: i64) -> Result<PreservedValue, E> {
            Ok(PreservedValue::Number(v.to_string()))
        }
        fn visit_u64<E: de::Error>(self, v: u64) -> Result<PreservedValue, E> {
            Ok(PreservedValue::Number(v.to_string()))
        }
        fn visit_f64<E: de::Error>(self, v: f64) -> Result<PreservedValue, E> {
            if !v.is_finite() {
                return Err(E::custom("non-finite number in preferences"));
            }
            Ok(PreservedValue::Number(format!("{v:?}")))
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<PreservedValue, E> {
            if v.chars().count() > MAX_PRESERVED_STRING_CHARS {
                return Err(E::custom("preferences string too long"));
            }
            Ok(PreservedValue::String(v.to_owned()))
        }
        fn visit_string<E: de::Error>(self, v: String) -> Result<PreservedValue, E> {
            if v.chars().count() > MAX_PRESERVED_STRING_CHARS {
                return Err(E::custom("preferences string too long"));
            }
            Ok(PreservedValue::String(v))
        }
        fn visit_unit<E: de::Error>(self) -> Result<PreservedValue, E> {
            Ok(PreservedValue::Null)
        }
        fn visit_none<E: de::Error>(self) -> Result<PreservedValue, E> {
            Ok(PreservedValue::Null)
        }
        fn visit_some<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<PreservedValue, D::Error> {
            deserialize_preserved(deserializer, self.0)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<PreservedValue, A::Error> {
            let mut items = Vec::new();
            while let Some(item) = seq.next_element_seed(PreservedSeed(self.0 + 1))? {
                items.push(item);
                if items.len() > MAX_PRESERVED_ENTRIES {
                    return Err(de::Error::custom("preferences array too long"));
                }
            }
            Ok(PreservedValue::Seq(items))
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<PreservedValue, A::Error> {
            let mut entries: Vec<(String, PreservedValue)> = Vec::new();
            while let Some(key) = map.next_key::<String>()? {
                if key.chars().count() > 128 {
                    return Err(de::Error::custom("preferences key too long"));
                }
                if entries.iter().any(|(k, _)| *k == key) {
                    return Err(de::Error::custom("duplicate field in preferences"));
                }
                let value = map.next_value_seed(PreservedSeed(self.0 + 1))?;
                entries.push((key, value));
                if entries.len() > MAX_PRESERVED_ENTRIES {
                    return Err(de::Error::custom("preferences object too large"));
                }
            }
            Ok(PreservedValue::Map(entries))
        }
    }

    struct PreservedSeed(usize);
    impl<'de> de::DeserializeSeed<'de> for PreservedSeed {
        type Value = PreservedValue;
        fn deserialize<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<PreservedValue, D::Error> {
            deserialize_preserved(deserializer, self.0)
        }
    }

    deserializer.deserialize_any(PreservedVisitor(depth))
}

impl<'de> Deserialize<'de> for PreservedValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_preserved(deserializer, 0)
    }
}

/// Tombstone bit for an enum-typed preserved path, or 0 for a
/// preserved unknown *field* (never superseded by a typed value).
fn preserved_superseded_bit(path: &str) -> u8 {
    match path {
        "languages.subtitles" => 1 << 0,
        "appearance.theme" => 1 << 1,
        "playback.quality_cap" => 1 << 2,
        "performance.hardware_decoding" => 1 << 3,
        _ => 0,
    }
}

/// `true` while an enum field currently differs from the fallback
/// default its preserved unknown variant loaded as.
fn preserved_diverged(prefs: &Preferences, path: &str) -> bool {
    match path {
        "languages.subtitles" => prefs.languages.subtitles != SubtitlePreference::Automatic,
        "appearance.theme" => prefs.appearance.theme != ThemePreference::Dark,
        "playback.quality_cap" => prefs.playback.quality_cap != QualityCap::Unlimited,
        "performance.hardware_decoding" => {
            prefs.performance.hardware_decoding != HardwareDecoding::Auto
        }
        _ => false,
    }
}

impl Preferences {
    /// Records a tombstone for every preserved enum variant
    /// whose field has diverged from its fallback. Called from
    /// the `&self` observation points (serialize,
    /// `preserved_fields`): a direct field assignment away from
    /// the fallback is only visible there, and once seen, the
    /// supersession sticks even if the field returns to the
    /// fallback (SET-2).
    fn record_superseded(&self) {
        let mut bits = 0u8;
        for path in self.preserved.keys() {
            if preserved_diverged(self, path) {
                bits |= preserved_superseded_bit(path);
            }
        }
        if bits != 0 {
            self.superseded.fetch_or(bits, Ordering::Relaxed);
        }
    }
}

/// Whether the preserved value at `path` has been superseded:
/// the field diverged from its fallback at some observation
/// point, or is diverged right now.
fn preserved_superseded(prefs: &Preferences, path: &str) -> bool {
    prefs.record_superseded();
    let bit = preserved_superseded_bit(path);
    bit != 0 && prefs.superseded.load(Ordering::Relaxed) & bit != 0
}

impl Serialize for Preferences {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Build each section as a preserved-value map so unknown
        // fields merge back in beside the typed ones.
        let text = |s: &str| PreservedValue::String(s.to_owned());
        let boolean = PreservedValue::Bool;
        let subtitles = match &self.languages.subtitles {
            SubtitlePreference::Off => text("off"),
            SubtitlePreference::Automatic => text("automatic"),
            SubtitlePreference::Preferred(tag) => {
                PreservedValue::Map(vec![("preferred".to_owned(), text(tag.as_str()))])
            }
        };
        let quality_cap = match self.playback.quality_cap {
            QualityCap::Unlimited => text("unlimited"),
            QualityCap::MaxHeight(height) => PreservedValue::Map(vec![(
                "max_height".to_owned(),
                PreservedValue::Number(height.to_string()),
            )]),
        };
        let mut languages = vec![
            ("subtitles".to_owned(), subtitles),
            (
                "prefer_forced_subtitles".to_owned(),
                boolean(self.languages.prefer_forced_subtitles),
            ),
        ];
        // Only when true: a false SDH preference keeps the
        // pre-field blob shape (and an unknown preserved
        // `prefer_sdh_subtitles` from a newer build merges back
        // untouched instead of being overwritten by our false).
        if self.languages.prefer_sdh_subtitles {
            languages.push(("prefer_sdh_subtitles".to_owned(), boolean(true)));
        }
        if let Some(audio) = &self.languages.audio {
            languages.insert(0, ("audio".to_owned(), text(audio.as_str())));
        }
        let sections: [(&str, Vec<(String, PreservedValue)>); 5] = [
            ("languages", languages),
            (
                "appearance",
                vec![
                    (
                        "theme".to_owned(),
                        text(match self.appearance.theme {
                            ThemePreference::System => "system",
                            ThemePreference::Dark => "dark",
                        }),
                    ),
                    (
                        "compact_sidebar".to_owned(),
                        boolean(self.appearance.compact_sidebar),
                    ),
                    (
                        "reduce_motion".to_owned(),
                        boolean(self.appearance.reduce_motion),
                    ),
                    (
                        "ui_scale".to_owned(),
                        PreservedValue::Number(self.appearance.ui_scale.percent().to_string()),
                    ),
                ],
            ),
            (
                "playback",
                vec![
                    (
                        "autoplay_next_episode".to_owned(),
                        boolean(self.playback.autoplay_next_episode),
                    ),
                    (
                        "resume_where_left_off".to_owned(),
                        boolean(self.playback.resume_where_left_off),
                    ),
                    ("quality_cap".to_owned(), quality_cap),
                    (
                        "volume".to_owned(),
                        PreservedValue::Number(self.playback.volume.percent().to_string()),
                    ),
                    ("muted".to_owned(), boolean(self.playback.muted)),
                    (
                        "speed".to_owned(),
                        // `{:?}` keeps a decimal point (1.0, not
                        // 1) and is exact for milliunits.
                        PreservedValue::Number(format!("{:?}", self.playback.speed.multiplier())),
                    ),
                ],
            ),
            (
                "performance",
                vec![
                    (
                        "hardware_decoding".to_owned(),
                        text(match self.performance.hardware_decoding {
                            HardwareDecoding::Auto => "auto",
                            HardwareDecoding::Off => "off",
                        }),
                    ),
                    (
                        "cache_limit".to_owned(),
                        PreservedValue::Number(
                            self.performance.cache_limit.megabytes().to_string(),
                        ),
                    ),
                ],
            ),
            (
                "privacy",
                vec![
                    (
                        "anonymous_diagnostics".to_owned(),
                        boolean(self.privacy.anonymous_diagnostics),
                    ),
                    (
                        "clear_history_on_exit".to_owned(),
                        boolean(self.privacy.clear_history_on_exit),
                    ),
                ],
            ),
        ];

        let mut map = serializer.serialize_map(Some(6))?;
        map.serialize_entry("version", &self.version)?;
        for (name, mut fields) in sections {
            for (path, value) in &self.preserved {
                let Some(field) = path
                    .strip_prefix(name)
                    .and_then(|rest| rest.strip_prefix('.'))
                else {
                    continue;
                };
                if preserved_superseded(self, path) {
                    continue;
                }
                // A preserved enum variant replaces the fallback
                // default; an unknown field is added beside.
                match fields.iter_mut().find(|(k, _)| k == field) {
                    Some(slot) => slot.1 = value.clone(),
                    None => fields.push((field.to_owned(), value.clone())),
                }
            }
            map.serialize_entry(name, &PreservedValue::Map(fields))?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Preferences {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PreferencesVisitor;

        impl<'de> Visitor<'de> for PreferencesVisitor {
            type Value = Preferences;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a preferences object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Preferences, A::Error> {
                let mut prefs = Preferences::default();
                let mut seen: Vec<String> = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    if seen.contains(&key) {
                        return Err(de::Error::custom("duplicate field in preferences"));
                    }
                    seen.push(key.clone());
                    let value = map.next_value::<PreservedValue>()?;
                    match key.as_str() {
                        "version" => {
                            prefs.version = value
                                .as_u64()
                                .and_then(|v| u32::try_from(v).ok())
                                .ok_or_else(|| {
                                    de::Error::custom("preferences version must be an integer")
                                })?;
                        }
                        "languages" => {
                            prefs.languages = parse_languages(value, &mut prefs.preserved)?;
                        }
                        "appearance" => {
                            prefs.appearance = parse_appearance(value, &mut prefs.preserved)?;
                        }
                        "playback" => {
                            prefs.playback = parse_playback(value, &mut prefs.preserved)?;
                        }
                        "performance" => {
                            prefs.performance = parse_performance(value, &mut prefs.preserved)?;
                        }
                        "privacy" => {
                            prefs.privacy = parse_privacy(value, &mut prefs.preserved)?;
                        }
                        other => {
                            // Unknown top-level key: legacy flat
                            // blob, typo'd section, or a newer
                            // section that must bump `version`.
                            // Reject whole rather than silently
                            // defaulting/stripping (CORE-2). The
                            // key is truncated in the message.
                            let shown: String = other.chars().take(64).collect();
                            return Err(de::Error::custom(format!(
                                "unknown top-level preferences field `{shown}`; \
                                 legacy flat settings must go through LegacyPreferences"
                            )));
                        }
                    }
                }
                let total: usize = prefs.preserved.values().map(PreservedValue::size).sum();
                if total > MAX_PRESERVED_TOTAL {
                    return Err(de::Error::custom(
                        "preserved unknown preferences content too large",
                    ));
                }
                prefs
                    .validate()
                    .map_err(|e| de::Error::custom(e.to_string()))?;
                Ok(prefs)
            }
        }

        // Object only: deserialize_map refuses the seq form.
        deserializer.deserialize_map(PreferencesVisitor)
    }
}

fn section_fields<E: de::Error>(
    section: &str,
    value: PreservedValue,
) -> Result<Vec<(String, PreservedValue)>, E> {
    match value {
        PreservedValue::Map(fields) => Ok(fields),
        _ => Err(E::custom(format!(
            "preferences section `{section}` must be an object"
        ))),
    }
}

fn bool_field<E: de::Error>(section: &str, field: &str, value: &PreservedValue) -> Result<bool, E> {
    value.as_bool().ok_or_else(|| {
        E::custom(format!(
            "preferences field `{section}.{field}` must be a boolean"
        ))
    })
}

fn parse_languages<E: de::Error>(
    value: PreservedValue,
    preserved: &mut BTreeMap<String, PreservedValue>,
) -> Result<LanguagePreferences, E> {
    let mut out = LanguagePreferences::default();
    for (field, value) in section_fields("languages", value)? {
        match field.as_str() {
            "audio" => match &value {
                PreservedValue::Null => out.audio = None,
                PreservedValue::String(tag) => {
                    out.audio =
                        Some(LanguageTag::parse(tag).map_err(|e| E::custom(e.to_string()))?);
                }
                _ => {
                    return Err(E::custom(
                        "preferences field `languages.audio` must be a string or null",
                    ))
                }
            },
            "subtitles" => {
                out.subtitles = match &value {
                    PreservedValue::String(s) if s == "off" => SubtitlePreference::Off,
                    PreservedValue::String(s) if s == "automatic" => SubtitlePreference::Automatic,
                    PreservedValue::Map(entries)
                        if entries.len() == 1 && entries[0].0 == "preferred" =>
                    {
                        let tag = entries[0].1.as_str().ok_or_else(|| {
                            E::custom("preferences field `languages.subtitles.preferred` must be a string")
                        })?;
                        SubtitlePreference::Preferred(
                            LanguageTag::parse(tag).map_err(|e| E::custom(e.to_string()))?,
                        )
                    }
                    // Unknown variant from a newer build: fall
                    // back for this field only, preserve verbatim.
                    PreservedValue::String(_) | PreservedValue::Map(_) => {
                        preserved.insert("languages.subtitles".to_owned(), value);
                        SubtitlePreference::Automatic
                    }
                    _ => {
                        return Err(E::custom(
                            "preferences field `languages.subtitles` must be a string or object",
                        ))
                    }
                };
            }
            "prefer_forced_subtitles" => {
                out.prefer_forced_subtitles = bool_field("languages", &field, &value)?;
            }
            "prefer_sdh_subtitles" => {
                out.prefer_sdh_subtitles = bool_field("languages", &field, &value)?;
            }
            _ => {
                preserved.insert(format!("languages.{field}"), value);
            }
        }
    }
    Ok(out)
}

fn parse_appearance<E: de::Error>(
    value: PreservedValue,
    preserved: &mut BTreeMap<String, PreservedValue>,
) -> Result<AppearancePreferences, E> {
    let mut out = AppearancePreferences::default();
    for (field, value) in section_fields("appearance", value)? {
        match field.as_str() {
            "theme" => {
                out.theme = match value.as_str() {
                    Some("dark") => ThemePreference::Dark,
                    Some("system") => ThemePreference::System,
                    Some(_) => {
                        preserved.insert("appearance.theme".to_owned(), value);
                        ThemePreference::Dark
                    }
                    None => {
                        return Err(E::custom(
                            "preferences field `appearance.theme` must be a string",
                        ))
                    }
                };
            }
            "compact_sidebar" => out.compact_sidebar = bool_field("appearance", &field, &value)?,
            "reduce_motion" => out.reduce_motion = bool_field("appearance", &field, &value)?,
            "ui_scale" => {
                let percent = value
                    .as_u64()
                    .and_then(|v| u16::try_from(v).ok())
                    .ok_or_else(|| {
                        E::custom("preferences field `appearance.ui_scale` must be an integer")
                    })?;
                out.ui_scale =
                    UiScalePercent::new(percent).map_err(|e| E::custom(e.to_string()))?;
            }
            _ => {
                preserved.insert(format!("appearance.{field}"), value);
            }
        }
    }
    Ok(out)
}

fn parse_playback<E: de::Error>(
    value: PreservedValue,
    preserved: &mut BTreeMap<String, PreservedValue>,
) -> Result<PlaybackPreferences, E> {
    let mut out = PlaybackPreferences::default();
    for (field, value) in section_fields("playback", value)? {
        match field.as_str() {
            "autoplay_next_episode" => {
                out.autoplay_next_episode = bool_field("playback", &field, &value)?;
            }
            "resume_where_left_off" => {
                out.resume_where_left_off = bool_field("playback", &field, &value)?;
            }
            "quality_cap" => {
                out.quality_cap = match &value {
                    PreservedValue::String(s) if s == "unlimited" => QualityCap::Unlimited,
                    PreservedValue::Map(entries)
                        if entries.len() == 1 && entries[0].0 == "max_height" =>
                    {
                        let height = entries[0]
                            .1
                            .as_u64()
                            .and_then(|v| u16::try_from(v).ok())
                            .ok_or_else(|| {
                                E::custom("preferences field `playback.quality_cap.max_height` must be an integer")
                            })?;
                        QualityCap::capped_at(height).map_err(|e| E::custom(e.to_string()))?
                    }
                    PreservedValue::String(_) | PreservedValue::Map(_) => {
                        preserved.insert("playback.quality_cap".to_owned(), value);
                        QualityCap::Unlimited
                    }
                    _ => {
                        return Err(E::custom(
                            "preferences field `playback.quality_cap` must be a string or object",
                        ))
                    }
                };
            }
            "volume" => {
                let percent = value
                    .as_u64()
                    .and_then(|v| u16::try_from(v).ok())
                    .ok_or_else(|| {
                        E::custom("preferences field `playback.volume` must be an integer")
                    })?;
                out.volume = VolumePercent::new(percent).map_err(|e| E::custom(e.to_string()))?;
            }
            "muted" => out.muted = bool_field("playback", &field, &value)?,
            "speed" => {
                let multiplier = value.as_f64().ok_or_else(|| {
                    E::custom("preferences field `playback.speed` must be a number")
                })?;
                out.speed = PlaybackSpeed::from_multiplier(multiplier)
                    .map_err(|e| E::custom(e.to_string()))?;
            }
            _ => {
                preserved.insert(format!("playback.{field}"), value);
            }
        }
    }
    Ok(out)
}

fn parse_performance<E: de::Error>(
    value: PreservedValue,
    preserved: &mut BTreeMap<String, PreservedValue>,
) -> Result<PerformancePreferences, E> {
    let mut out = PerformancePreferences::default();
    for (field, value) in section_fields("performance", value)? {
        match field.as_str() {
            "hardware_decoding" => {
                out.hardware_decoding =
                    match value.as_str() {
                        Some("auto") => HardwareDecoding::Auto,
                        Some("off") => HardwareDecoding::Off,
                        Some(_) => {
                            preserved.insert("performance.hardware_decoding".to_owned(), value);
                            HardwareDecoding::Auto
                        }
                        None => return Err(E::custom(
                            "preferences field `performance.hardware_decoding` must be a string",
                        )),
                    };
            }
            "cache_limit" => {
                let megabytes = value
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or_else(|| {
                        E::custom("preferences field `performance.cache_limit` must be an integer")
                    })?;
                out.cache_limit =
                    CacheLimitMb::new(megabytes).map_err(|e| E::custom(e.to_string()))?;
            }
            _ => {
                preserved.insert(format!("performance.{field}"), value);
            }
        }
    }
    Ok(out)
}

fn parse_privacy<E: de::Error>(
    value: PreservedValue,
    preserved: &mut BTreeMap<String, PreservedValue>,
) -> Result<PrivacyPreferences, E> {
    let mut out = PrivacyPreferences::default();
    for (field, value) in section_fields("privacy", value)? {
        match field.as_str() {
            "anonymous_diagnostics" => {
                out.anonymous_diagnostics = bool_field("privacy", &field, &value)?;
            }
            "clear_history_on_exit" => {
                out.clear_history_on_exit = bool_field("privacy", &field, &value)?;
            }
            _ => {
                preserved.insert(format!("privacy.{field}"), value);
            }
        }
    }
    Ok(out)
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            version: PREFERENCES_VERSION,
            languages: LanguagePreferences::default(),
            appearance: AppearancePreferences::default(),
            playback: PlaybackPreferences::default(),
            performance: PerformancePreferences::default(),
            privacy: PrivacyPreferences::default(),
            preserved: BTreeMap::new(),
            superseded: AtomicU8::new(0),
        }
    }
}

impl Preferences {
    /// Schema version of this value (always
    /// [`PREFERENCES_VERSION`] for values this build constructs
    /// or accepts).
    pub fn version(&self) -> u32 {
        self.version
    }

    /// Paths (`section.field`) of unknown section fields / enum
    /// variants preserved from the stored blob and written back
    /// on serialize (CORE-2). Empty for a blob this build fully
    /// understands. A preserved enum variant drops out of this
    /// list once the field is changed away from its fallback,
    /// and stays out if the field is changed back (SET-2).
    pub fn preserved_fields(&self) -> impl Iterator<Item = &str> {
        self.preserved
            .keys()
            .filter(|path| !preserved_superseded(self, path))
            .map(String::as_str)
    }

    /// Drops every preserved unknown field/variant, so the next
    /// serialize writes only fields this build understands. The
    /// explicit counterpart to preservation: call only when the
    /// user resets settings, never as a load side effect.
    pub fn clear_preserved_fields(&mut self) {
        self.preserved.clear();
        self.superseded.store(0, Ordering::Relaxed);
    }

    /// Sets the theme, dropping any preserved unknown theme
    /// variant immediately (SET-2). Prefer the `set_*` setters
    /// over direct field assignment for these four enum fields:
    /// assignment is only observed as a supersession at the next
    /// serialize/`preserved_fields` call, so an away-and-back
    /// assignment with no observation in between would still
    /// resave the preserved variant.
    pub fn set_theme(&mut self, theme: ThemePreference) {
        self.appearance.theme = theme;
        self.preserved.remove("appearance.theme");
    }

    /// Sets the subtitle preference, dropping any preserved
    /// unknown subtitle variant immediately. See
    /// [`set_theme`](Self::set_theme).
    pub fn set_subtitle_preference(&mut self, subtitles: SubtitlePreference) {
        self.languages.subtitles = subtitles;
        self.preserved.remove("languages.subtitles");
    }

    /// Sets the quality cap, dropping any preserved unknown
    /// quality-cap variant immediately. See
    /// [`set_theme`](Self::set_theme).
    pub fn set_quality_cap(&mut self, quality_cap: QualityCap) {
        self.playback.quality_cap = quality_cap;
        self.preserved.remove("playback.quality_cap");
    }

    /// Sets hardware decoding, dropping any preserved unknown
    /// hardware-decoding variant immediately. See
    /// [`set_theme`](Self::set_theme).
    pub fn set_hardware_decoding(&mut self, hardware_decoding: HardwareDecoding) {
        self.performance.hardware_decoding = hardware_decoding;
        self.preserved.remove("performance.hardware_decoding");
    }

    /// Validates every field whose type does not already enforce
    /// its bounds. Called on deserialize; call it again after
    /// mutating public fields before persisting.
    pub fn validate(&self) -> ValidationResult<()> {
        if self.version == 0 || self.version > PREFERENCES_VERSION {
            return Err(ValidationError::OutOfRange {
                field: "preferences_version",
                value: self.version.to_string(),
            });
        }
        // UiScalePercent / CacheLimitMb / LanguageTag enforce
        // their own bounds at construction; QualityCap does not
        // (its deserialize is a plain enum), so check it here.
        // VolumePercent / PlaybackSpeed enforce their own bounds.
        self.playback.quality_cap.validate()
    }

    /// Classifies a stored blob for the save journey (SET-1).
    /// Core does no I/O and owns no JSON dependency, so the app
    /// passes the raw stored value (`T`, e.g. `serde_json::Value`)
    /// and its decoder; core owns what the outcome *means*:
    ///
    /// - `None` → [`PreferencesLoad::Absent`]: never stored.
    ///   Distinct from stored defaults, so behaviour like
    ///   autoplay never turns itself on without a stored choice.
    /// - Decode succeeds → [`PreferencesLoad::Loaded`], unknown
    ///   fields/variants preserved for resave as usual.
    /// - Decode fails (corrupt blob, future `version`, unknown
    ///   top-level section, out-of-bounds value) →
    ///   [`PreferencesLoad::Quarantined`]: the raw value is
    ///   carried verbatim with the failure reason. The session
    ///   runs on [`PreferencesLoad::session_preferences`]
    ///   (defaults), the reason is surfaced to the user once,
    ///   and [`plan_save`](Self::plan_save) will not let a save
    ///   overwrite the blob until it has been copied to
    ///   [`PREFERENCES_QUARANTINE_SETTINGS_KEY`].
    pub fn load_stored_value<T>(
        raw: Option<T>,
        decode: impl FnOnce(&T) -> Result<Preferences, String>,
    ) -> PreferencesLoad<T> {
        match raw {
            None => PreferencesLoad::Absent,
            Some(raw) => match decode(&raw) {
                Ok(prefs) => PreferencesLoad::Loaded(prefs),
                Err(reason) => PreferencesLoad::Quarantined(QuarantinedPreferences { raw, reason }),
            },
        }
    }

    /// Plans saving `self` over whatever is currently stored.
    /// The app executes the plan in order:
    ///
    /// 1. If [`PreferencesSavePlan::quarantine`] is present,
    ///    write its raw value verbatim under
    ///    [`QuarantinedPreferences::key`]. If that write fails,
    ///    abort the save — overwriting the unreadable blob
    ///    without its quarantine copy is exactly the SET-1/SET-3
    ///    data loss this prevents.
    /// 2. Serialize `self` (unknown preserved fields ride along)
    ///    and write it under
    ///    [`PreferencesSavePlan::preferences_key`].
    ///
    /// An invalid `self` (see [`validate`](Self::validate)) is
    /// an error and produces no plan: nothing is written.
    pub fn plan_save<T>(
        &self,
        existing: PreferencesLoad<T>,
    ) -> ValidationResult<PreferencesSavePlan<T>> {
        self.validate()?;
        Ok(PreferencesSavePlan {
            quarantine: existing.into_quarantine(),
        })
    }

    /// Copy with the audio-language preference replaced; the
    /// subtitle preference is preserved exactly.
    pub fn with_audio_language(mut self, audio: Option<LanguageTag>) -> Self {
        self.languages.audio = audio;
        self
    }

    /// Copy with the subtitle preference replaced; the
    /// audio-language preference is preserved exactly.
    pub fn with_subtitle_preference(mut self, subtitles: SubtitlePreference) -> Self {
        // An explicit choice supersedes a preserved unknown
        // variant even when it equals the fallback (SET-2).
        self.set_subtitle_preference(subtitles);
        self
    }

    /// Migrates the pre-schema flat settings blob. See
    /// [`LegacyPreferences`] and [`MigrationOutcome`].
    pub fn migrate_legacy(mut legacy: LegacyPreferences) -> MigrationOutcome {
        let mut prefs = Self::default();
        // Parse-level drops (unknown/wrong-typed/duplicate keys,
        // encounter order) first; semantic drops below append.
        let mut dropped: Vec<String> = std::mem::take(&mut legacy.dropped_keys);

        if let Some(compact) = legacy.compact_sidebar {
            prefs.appearance.compact_sidebar = compact;
        }
        if let Some(reduce) = legacy.reduce_motion {
            prefs.appearance.reduce_motion = reduce;
        }
        if let Some(theme) = legacy.theme.as_deref() {
            match theme.trim().to_ascii_lowercase().as_str() {
                "dark" => prefs.appearance.theme = ThemePreference::Dark,
                "system" | "auto" => prefs.appearance.theme = ThemePreference::System,
                _ => dropped.push("theme".to_owned()),
            }
        }
        if let Some(autoplay) = legacy.autoplay_next_episode {
            prefs.playback.autoplay_next_episode = autoplay;
        }
        if let Some(resume) = legacy.resume_where_left_off {
            prefs.playback.resume_where_left_off = resume;
        }
        if let Some(hardware) = legacy.hardware_decoding {
            prefs.performance.hardware_decoding = if hardware {
                HardwareDecoding::Auto
            } else {
                HardwareDecoding::Off
            };
        }
        if let Some(language) = legacy.preferred_audio_language.as_deref() {
            match LanguageTag::parse(language) {
                Ok(tag) => prefs.languages.audio = Some(tag),
                Err(_) => dropped.push("preferred_audio_language".to_owned()),
            }
        }
        // An explicit subtitle language beats the on/off toggle;
        // the toggle only decides between Off and Automatic.
        let subtitle_language =
            legacy
                .preferred_subtitle_language
                .as_deref()
                .and_then(|language| match LanguageTag::parse(language) {
                    Ok(tag) => Some(tag),
                    Err(_) => {
                        dropped.push("preferred_subtitle_language".to_owned());
                        None
                    }
                });
        prefs.languages.subtitles = match (subtitle_language, legacy.subtitles_by_default) {
            (Some(tag), _) => SubtitlePreference::Preferred(tag),
            (None, Some(false)) => SubtitlePreference::Off,
            (None, _) => SubtitlePreference::Automatic,
        };
        if let Some(forced) = legacy.prefer_forced_subtitles {
            prefs.languages.prefer_forced_subtitles = forced;
        }
        if let Some(diagnostics) = legacy.anonymous_diagnostics {
            prefs.privacy.anonymous_diagnostics = diagnostics;
        }
        if let Some(clear) = legacy.clear_history_on_exit {
            prefs.privacy.clear_history_on_exit = clear;
        }
        if let Some(volume) = legacy.volume {
            prefs.playback.volume = volume;
        }
        if let Some(muted) = legacy.muted {
            prefs.playback.muted = muted;
        }
        if let Some(speed) = legacy.speed {
            prefs.playback.speed = speed;
        }

        MigrationOutcome {
            preferences: prefs,
            onboarding_seen: legacy.onboarding_seen,
            show_sample_artwork: legacy.show_sample_artwork,
            dropped_keys: dropped,
        }
    }
}

// ---------------------------------------------------------------------------
// Stored-blob load / quarantine / save plan (SET-1)
// ---------------------------------------------------------------------------

/// A stored preferences blob this build could not read, carried
/// verbatim. `T` is the app's raw stored representation (e.g.
/// `serde_json::Value`); core never interprets or rewrites it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuarantinedPreferences<T> {
    raw: T,
    reason: String,
}

impl<T> QuarantinedPreferences<T> {
    /// The raw stored value, exactly as read.
    pub fn raw(&self) -> &T {
        &self.raw
    }

    /// Consumes the quarantine, yielding the raw stored value
    /// for the app to write under [`key`](Self::key).
    pub fn into_raw(self) -> T {
        self.raw
    }

    /// Why the blob could not be read (the decoder's error),
    /// for the one-per-session user-facing banner (SET-4).
    pub fn reason(&self) -> &str {
        &self.reason
    }

    /// `app_settings` key the raw value must be copied to before
    /// the live preferences key may be overwritten.
    pub fn key(&self) -> &'static str {
        PREFERENCES_QUARANTINE_SETTINGS_KEY
    }
}

/// Outcome of reading the stored preferences blob; see
/// [`Preferences::load_stored_value`]. The three states must
/// stay distinct: absent and quarantined both run the session
/// on defaults, but only quarantined constrains the next save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreferencesLoad<T> {
    /// Nothing stored yet; no choice has been made.
    Absent,
    /// Stored blob decoded; preserved unknown content rides
    /// along for resave.
    Loaded(Preferences),
    /// Stored blob exists but this build cannot read it. It
    /// must not be overwritten before quarantine (SET-1).
    Quarantined(QuarantinedPreferences<T>),
}

impl<T> PreferencesLoad<T> {
    /// `true` when nothing was stored.
    pub fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }

    /// `true` when a stored blob decoded successfully.
    pub fn is_loaded(&self) -> bool {
        matches!(self, Self::Loaded(_))
    }

    /// `true` when a stored blob could not be read and is
    /// quarantined.
    pub fn is_quarantined(&self) -> bool {
        matches!(self, Self::Quarantined(_))
    }

    /// The preferences to run this session on: the loaded value,
    /// or defaults when absent/quarantined. Defaults here are a
    /// session fallback only — they become stored only through
    /// an explicit save planned by [`Preferences::plan_save`].
    pub fn session_preferences(&self) -> Preferences {
        match self {
            Self::Loaded(prefs) => prefs.clone(),
            Self::Absent | Self::Quarantined(_) => Preferences::default(),
        }
    }

    /// The quarantine, when the stored blob was unreadable.
    pub fn quarantine(&self) -> Option<&QuarantinedPreferences<T>> {
        match self {
            Self::Quarantined(quarantine) => Some(quarantine),
            Self::Absent | Self::Loaded(_) => None,
        }
    }

    /// Consumes the outcome, yielding the quarantine if any.
    pub fn into_quarantine(self) -> Option<QuarantinedPreferences<T>> {
        match self {
            Self::Quarantined(quarantine) => Some(quarantine),
            Self::Absent | Self::Loaded(_) => None,
        }
    }
}

/// What a save may do, in execution order; see
/// [`Preferences::plan_save`]. The plan carries no preferences
/// value: the caller serializes the value it planned with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreferencesSavePlan<T> {
    quarantine: Option<QuarantinedPreferences<T>>,
}

impl<T> PreferencesSavePlan<T> {
    /// Quarantine copy to write first, when the save replaces
    /// an unreadable blob. `None` for absent/loaded blobs.
    pub fn quarantine(&self) -> Option<&QuarantinedPreferences<T>> {
        self.quarantine.as_ref()
    }

    /// Consumes the plan, yielding the quarantine copy to write
    /// first, if any.
    pub fn into_quarantine(self) -> Option<QuarantinedPreferences<T>> {
        self.quarantine
    }

    /// `app_settings` key the serialized preferences are written
    /// to, after any quarantine copy has succeeded.
    pub fn preferences_key(&self) -> &'static str {
        PREFERENCES_SETTINGS_KEY
    }
}

// ---------------------------------------------------------------------------
// Legacy flat blob
// ---------------------------------------------------------------------------

/// The pre-schema settings shape: one flat object of booleans (the
/// old app `Settings`, including the seven fields the settings
/// shave removed from the UI but old blobs may still carry), plus
/// the `theme` string older builds stored as its own
/// `app_settings` value and flat language keys.
///
/// Every field is optional: absent (or `null`) means "never
/// chosen", which migrates to the typed default rather than to a
/// guessed `false`. Parsing is per-field tolerant (SET-6): an
/// unknown key, a wrong-typed value, or a duplicate/alias
/// conflict drops only that key and records it in
/// [`dropped_keys`](Self::dropped_keys) instead of failing the
/// whole migration; the remaining fields still migrate. Only a
/// non-object blob (or a value beyond the preserved-content
/// bounds) is a deserialize error. Deserialize the stored legacy
/// JSON into this, then call [`Preferences::migrate_legacy`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacyPreferences {
    /// → `appearance.compact_sidebar`
    pub compact_sidebar: Option<bool>,
    /// → `appearance.reduce_motion`
    pub reduce_motion: Option<bool>,
    /// `"dark"` / `"system"` → `appearance.theme`
    pub theme: Option<String>,
    /// → `playback.autoplay_next_episode`
    pub autoplay_next_episode: Option<bool>,
    /// → `playback.resume_where_left_off`
    pub resume_where_left_off: Option<bool>,
    /// `true` → `performance.hardware_decoding = Auto`,
    /// `false` → `Off`
    pub hardware_decoding: Option<bool>,
    /// → `languages.audio` (alias `audio_language`; the
    /// canonical key wins when both are present)
    pub preferred_audio_language: Option<String>,
    /// → `languages.subtitles = Preferred(..)` (alias
    /// `subtitle_language`; canonical wins)
    pub preferred_subtitle_language: Option<String>,
    /// `false` → `languages.subtitles = Off` (unless a subtitle
    /// language was also stored, which wins)
    pub subtitles_by_default: Option<bool>,
    /// → `languages.prefer_forced_subtitles`
    pub prefer_forced_subtitles: Option<bool>,
    /// → `privacy.anonymous_diagnostics`
    pub anonymous_diagnostics: Option<bool>,
    /// → `privacy.clear_history_on_exit`
    pub clear_history_on_exit: Option<bool>,
    /// → `playback.volume` (percent; out-of-range drops)
    pub volume: Option<VolumePercent>,
    /// → `playback.muted`
    pub muted: Option<bool>,
    /// → `playback.speed` (multiplier; out-of-range drops)
    pub speed: Option<PlaybackSpeed>,
    /// Not a preference: first-run state, surfaced on
    /// [`MigrationOutcome`] so migration cannot lose it.
    pub onboarding_seen: Option<bool>,
    /// Not a preference: dev-flag sample-artwork toggle, surfaced
    /// on [`MigrationOutcome`] for the same reason.
    pub show_sample_artwork: Option<bool>,
    /// Keys dropped while parsing the legacy blob — unknown
    /// keys, wrong-typed values, and duplicate/alias losers —
    /// in encounter order (SET-6). Carried into
    /// [`MigrationOutcome::dropped_keys`] by
    /// [`Preferences::migrate_legacy`]. Not serialized: it is a
    /// parse report, not a stored preference. Bounded (at most
    /// 256 entries, each truncated to 128 chars) so a corrupt
    /// blob cannot make the report itself unbounded.
    pub dropped_keys: Vec<String>,
}

/// Most dropped legacy keys reported; beyond this the report is
/// truncated rather than growing with a corrupt blob.
const MAX_LEGACY_DROPPED_KEYS: usize = 256;

fn report_legacy_dropped(dropped: &mut Vec<String>, key: &str) {
    if dropped.len() < MAX_LEGACY_DROPPED_KEYS {
        dropped.push(key.chars().take(128).collect());
    }
}

/// Per-field tolerant bool: `null` is absent; a wrong type or a
/// repeat of an already-filled field drops (and reports) only
/// this occurrence.
fn legacy_bool_field(
    slot: &mut Option<bool>,
    key: &str,
    value: PreservedValue,
    dropped: &mut Vec<String>,
) {
    match value {
        PreservedValue::Null => {}
        PreservedValue::Bool(b) if slot.is_none() => *slot = Some(b),
        _ => report_legacy_dropped(dropped, key),
    }
}

/// Per-field tolerant string, with alias precedence: the
/// canonical key replaces a value that came from its alias
/// (reporting the alias); an alias arriving after the canonical
/// key, a repeat, or a wrong-typed value drops only this
/// occurrence. `source` tracks which spelling filled `slot`.
fn legacy_string_field(
    slot: &mut Option<String>,
    source: &mut Option<&'static str>,
    canonical: &'static str,
    alias: Option<&'static str>,
    encountered: &'static str,
    value: PreservedValue,
    dropped: &mut Vec<String>,
) {
    let replaces_alias = encountered == canonical && alias.is_some() && *source == alias;
    if slot.is_some() && !replaces_alias {
        if !matches!(value, PreservedValue::Null) {
            report_legacy_dropped(dropped, encountered);
        }
        return;
    }
    match value {
        PreservedValue::Null => {}
        PreservedValue::String(s) => {
            if replaces_alias {
                report_legacy_dropped(dropped, alias.unwrap_or(canonical));
            }
            *slot = Some(s);
            *source = Some(encountered);
        }
        _ => report_legacy_dropped(dropped, canonical),
    }
}

impl Serialize for LegacyPreferences {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Same shape the derived impl wrote (every field, `null`
        // when absent); `dropped_keys` is a parse report and is
        // never stored.
        let mut map = serializer.serialize_map(Some(17))?;
        map.serialize_entry("compact_sidebar", &self.compact_sidebar)?;
        map.serialize_entry("reduce_motion", &self.reduce_motion)?;
        map.serialize_entry("theme", &self.theme)?;
        map.serialize_entry("autoplay_next_episode", &self.autoplay_next_episode)?;
        map.serialize_entry("resume_where_left_off", &self.resume_where_left_off)?;
        map.serialize_entry("hardware_decoding", &self.hardware_decoding)?;
        map.serialize_entry("preferred_audio_language", &self.preferred_audio_language)?;
        map.serialize_entry(
            "preferred_subtitle_language",
            &self.preferred_subtitle_language,
        )?;
        map.serialize_entry("subtitles_by_default", &self.subtitles_by_default)?;
        map.serialize_entry("prefer_forced_subtitles", &self.prefer_forced_subtitles)?;
        map.serialize_entry("anonymous_diagnostics", &self.anonymous_diagnostics)?;
        map.serialize_entry("clear_history_on_exit", &self.clear_history_on_exit)?;
        map.serialize_entry("onboarding_seen", &self.onboarding_seen)?;
        map.serialize_entry("show_sample_artwork", &self.show_sample_artwork)?;
        map.serialize_entry("volume", &self.volume)?;
        map.serialize_entry("muted", &self.muted)?;
        map.serialize_entry("speed", &self.speed)?;
        map.end()
    }
}

impl<'de> Deserialize<'de> for LegacyPreferences {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LegacyVisitor;

        impl<'de> Visitor<'de> for LegacyVisitor {
            type Value = LegacyPreferences;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a legacy preferences object")
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<LegacyPreferences, A::Error> {
                let mut legacy = LegacyPreferences::default();
                let mut theme_source = None;
                let mut audio_source = None;
                let mut subtitle_source = None;
                while let Some(key) = map.next_key::<String>()? {
                    // Bounded like preserved content: an
                    // oversized/deep value rejects the blob
                    // rather than being carried or skipped
                    // unbounded.
                    let value = map.next_value::<PreservedValue>()?;
                    let dropped = &mut legacy.dropped_keys;
                    match key.as_str() {
                        "compact_sidebar" => legacy_bool_field(
                            &mut legacy.compact_sidebar,
                            "compact_sidebar",
                            value,
                            dropped,
                        ),
                        "reduce_motion" => legacy_bool_field(
                            &mut legacy.reduce_motion,
                            "reduce_motion",
                            value,
                            dropped,
                        ),
                        "autoplay_next_episode" => legacy_bool_field(
                            &mut legacy.autoplay_next_episode,
                            "autoplay_next_episode",
                            value,
                            dropped,
                        ),
                        "resume_where_left_off" => legacy_bool_field(
                            &mut legacy.resume_where_left_off,
                            "resume_where_left_off",
                            value,
                            dropped,
                        ),
                        "hardware_decoding" => legacy_bool_field(
                            &mut legacy.hardware_decoding,
                            "hardware_decoding",
                            value,
                            dropped,
                        ),
                        "subtitles_by_default" => legacy_bool_field(
                            &mut legacy.subtitles_by_default,
                            "subtitles_by_default",
                            value,
                            dropped,
                        ),
                        "prefer_forced_subtitles" => legacy_bool_field(
                            &mut legacy.prefer_forced_subtitles,
                            "prefer_forced_subtitles",
                            value,
                            dropped,
                        ),
                        "anonymous_diagnostics" => legacy_bool_field(
                            &mut legacy.anonymous_diagnostics,
                            "anonymous_diagnostics",
                            value,
                            dropped,
                        ),
                        "clear_history_on_exit" => legacy_bool_field(
                            &mut legacy.clear_history_on_exit,
                            "clear_history_on_exit",
                            value,
                            dropped,
                        ),
                        "onboarding_seen" => legacy_bool_field(
                            &mut legacy.onboarding_seen,
                            "onboarding_seen",
                            value,
                            dropped,
                        ),
                        "show_sample_artwork" => legacy_bool_field(
                            &mut legacy.show_sample_artwork,
                            "show_sample_artwork",
                            value,
                            dropped,
                        ),
                        "muted" => legacy_bool_field(&mut legacy.muted, "muted", value, dropped),
                        // Numeric intent: wrong-typed or
                        // out-of-range drops alone and reports
                        // (SET-6), like the bool/string fields.
                        "volume" => match value {
                            PreservedValue::Null => {}
                            _ if legacy.volume.is_some() => {
                                report_legacy_dropped(dropped, "volume")
                            }
                            _ => match value
                                .as_u64()
                                .and_then(|v| u16::try_from(v).ok())
                                .and_then(|v| VolumePercent::new(v).ok())
                            {
                                Some(volume) => legacy.volume = Some(volume),
                                None => report_legacy_dropped(dropped, "volume"),
                            },
                        },
                        "speed" => match value {
                            PreservedValue::Null => {}
                            _ if legacy.speed.is_some() => report_legacy_dropped(dropped, "speed"),
                            _ => match value
                                .as_f64()
                                .and_then(|v| PlaybackSpeed::from_multiplier(v).ok())
                            {
                                Some(speed) => legacy.speed = Some(speed),
                                None => report_legacy_dropped(dropped, "speed"),
                            },
                        },
                        "theme" => legacy_string_field(
                            &mut legacy.theme,
                            &mut theme_source,
                            "theme",
                            None,
                            "theme",
                            value,
                            dropped,
                        ),
                        "preferred_audio_language" => legacy_string_field(
                            &mut legacy.preferred_audio_language,
                            &mut audio_source,
                            "preferred_audio_language",
                            Some("audio_language"),
                            "preferred_audio_language",
                            value,
                            dropped,
                        ),
                        "audio_language" => legacy_string_field(
                            &mut legacy.preferred_audio_language,
                            &mut audio_source,
                            "preferred_audio_language",
                            Some("audio_language"),
                            "audio_language",
                            value,
                            dropped,
                        ),
                        "preferred_subtitle_language" => legacy_string_field(
                            &mut legacy.preferred_subtitle_language,
                            &mut subtitle_source,
                            "preferred_subtitle_language",
                            Some("subtitle_language"),
                            "preferred_subtitle_language",
                            value,
                            dropped,
                        ),
                        "subtitle_language" => legacy_string_field(
                            &mut legacy.preferred_subtitle_language,
                            &mut subtitle_source,
                            "preferred_subtitle_language",
                            Some("subtitle_language"),
                            "subtitle_language",
                            value,
                            dropped,
                        ),
                        // Unknown legacy key: reported, never
                        // silently defaulted (SET-6).
                        _ => report_legacy_dropped(dropped, &key),
                    }
                }
                Ok(legacy)
            }
        }

        // Object only: deserialize_map refuses the seq form.
        deserializer.deserialize_map(LegacyVisitor)
    }
}

/// Result of [`Preferences::migrate_legacy`]: the typed value plus
/// everything that is not a preference or could not be carried
/// over, so the caller can persist/log it instead of losing it
/// silently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationOutcome {
    /// The migrated preferences (current schema version).
    pub preferences: Preferences,
    /// Legacy first-run flag, if the blob carried one.
    pub onboarding_seen: Option<bool>,
    /// Legacy dev sample-artwork toggle, if present.
    pub show_sample_artwork: Option<bool>,
    /// Legacy keys that could not be carried over, in the order
    /// they were dropped: unknown keys, wrong-typed values, and
    /// duplicate/alias losers from parsing (SET-6), then known
    /// keys whose values were unparseable and fell back to
    /// defaults (e.g. an invalid language tag). Empty on a clean
    /// migration.
    pub dropped_keys: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_the_shipped_behaviour() {
        let prefs = Preferences::default();
        assert_eq!(prefs.version(), PREFERENCES_VERSION);
        // Languages unset/automatic, forced subs on.
        assert_eq!(prefs.languages.audio, None);
        assert_eq!(prefs.languages.subtitles, SubtitlePreference::Automatic);
        assert!(prefs.languages.prefer_forced_subtitles);
        // Appearance: dark, labelled sidebar, motion on, 100%.
        assert_eq!(prefs.appearance.theme, ThemePreference::Dark);
        assert!(!prefs.appearance.compact_sidebar);
        assert!(!prefs.appearance.reduce_motion);
        assert_eq!(prefs.appearance.ui_scale.percent(), 100);
        // Playback/performance: autoplay + resume on, no cap,
        // hwdec auto, 256 MiB cache.
        assert!(prefs.playback.autoplay_next_episode);
        assert!(prefs.playback.resume_where_left_off);
        assert_eq!(prefs.playback.quality_cap, QualityCap::Unlimited);
        assert_eq!(prefs.playback.volume_percent(), 100);
        assert!(!prefs.playback.muted);
        assert_eq!(prefs.playback.speed_multiplier(), 1.0);
        assert_eq!(prefs.performance.hardware_decoding, HardwareDecoding::Auto);
        assert_eq!(prefs.performance.cache_limit.megabytes(), 256);
        // Privacy: diagnostics opt-in (off), history kept.
        assert!(!prefs.privacy.anonymous_diagnostics);
        assert!(!prefs.privacy.clear_history_on_exit);
        assert_eq!(prefs.privacy.on_exit_intent(), None);
        prefs.validate().unwrap();
    }

    #[test]
    fn audio_and_subtitle_prefs_are_independent() {
        let ja = LanguageTag::parse("ja").unwrap();
        let en = LanguageTag::parse("en").unwrap();
        let prefs = Preferences::default()
            .with_audio_language(Some(ja.clone()))
            .with_subtitle_preference(SubtitlePreference::Preferred(en.clone()));
        // Changing subtitles (including turning them off) must
        // not disturb the audio choice, and vice versa (SPI-07).
        let off = prefs
            .clone()
            .with_subtitle_preference(SubtitlePreference::Off);
        assert_eq!(off.languages.audio, Some(ja.clone()));
        assert!(off.languages.subtitles.is_off());
        let no_audio = prefs.with_audio_language(None);
        assert_eq!(
            no_audio.languages.subtitles,
            SubtitlePreference::Preferred(en)
        );
        // The track-selection adapter carries both.
        let track = off.languages.track_preferences();
        assert_eq!(track.audio, Some(ja));
        assert_eq!(track.subtitles, SubtitlePreference::Off);
    }

    #[test]
    fn serde_round_trip_and_partial_blob_defaults() {
        let prefs = Preferences {
            languages: LanguagePreferences {
                audio: Some(LanguageTag::parse("es-419").unwrap()),
                subtitles: SubtitlePreference::Off,
                prefer_forced_subtitles: false,
                prefer_sdh_subtitles: true,
            },
            appearance: AppearancePreferences {
                theme: ThemePreference::System,
                compact_sidebar: true,
                reduce_motion: true,
                ui_scale: UiScalePercent::new(125).unwrap(),
            },
            playback: PlaybackPreferences {
                autoplay_next_episode: false,
                resume_where_left_off: false,
                quality_cap: QualityCap::capped_at(1080).unwrap(),
                volume: VolumePercent::new(35).unwrap(),
                muted: true,
                speed: PlaybackSpeed::from_multiplier(0.75).unwrap(),
            },
            performance: PerformancePreferences {
                hardware_decoding: HardwareDecoding::Off,
                cache_limit: CacheLimitMb::new(0).unwrap(),
            },
            privacy: PrivacyPreferences {
                anonymous_diagnostics: true,
                clear_history_on_exit: true,
            },
            ..Preferences::default()
        };
        let json = serde_json::to_string(&prefs).unwrap();
        assert!(json.contains("\"version\":1"), "{json}");
        let back: Preferences = serde_json::from_str(&json).unwrap();
        assert_eq!(back, prefs);
        assert!(json.contains("\"prefer_sdh_subtitles\":true"), "{json}");
        // Pre-field blobs load with SDH off, and false stays
        // omitted so those blobs remain byte-stable on resave.
        let old: Preferences =
            serde_json::from_str(r#"{"languages":{"subtitles":"automatic"}}"#).unwrap();
        assert!(!old.languages.prefer_sdh_subtitles);
        assert!(!serde_json::to_string(&old)
            .unwrap()
            .contains("prefer_sdh_subtitles"));
        // Wrong-typed SDH value rejects like the forced field.
        assert!(serde_json::from_str::<Preferences>(
            r#"{"languages":{"prefer_sdh_subtitles":"yes"}}"#
        )
        .is_err());

        // Partial blobs: missing sections/fields default.
        let partial: Preferences =
            serde_json::from_str(r#"{"appearance":{"reduce_motion":true}}"#).unwrap();
        assert!(partial.appearance.reduce_motion);
        assert_eq!(partial.languages, LanguagePreferences::default());
        assert_eq!(partial.performance, PerformancePreferences::default());
        let empty: Preferences = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, Preferences::default());
        // Unknown top-level keys reject (CORE-2 tests cover the
        // preserved-inside-a-section case).
        assert!(
            serde_json::from_str::<Preferences>(r#"{"version":1,"future_section":{"x":1}}"#)
                .is_err()
        );
    }

    #[test]
    fn invalid_values_are_rejected_on_deserialize() {
        // Future schema: refuse rather than strip-and-resave.
        assert!(serde_json::from_str::<Preferences>(r#"{"version":99}"#).is_err());
        assert!(serde_json::from_str::<Preferences>(r#"{"version":0}"#).is_err());
        // Out-of-bounds scale / cache / quality cap.
        assert!(serde_json::from_str::<Preferences>(r#"{"appearance":{"ui_scale":400}}"#).is_err());
        assert!(
            serde_json::from_str::<Preferences>(r#"{"performance":{"cache_limit":999999}}"#)
                .is_err()
        );
        assert!(serde_json::from_str::<Preferences>(
            r#"{"playback":{"quality_cap":{"max_height":10}}}"#
        )
        .is_err());
        // Bad language tag rejects; an unknown theme variant
        // falls back per-field instead (CORE-2 tests).
        assert!(serde_json::from_str::<Preferences>(
            r#"{"languages":{"audio":"not a language!"}}"#
        )
        .is_err());
        // Constructors agree with deserialize bounds.
        assert!(UiScalePercent::new(74).is_err());
        assert!(UiScalePercent::new(151).is_err());
        assert_eq!(UiScalePercent::clamped(10_000).percent(), 150);
        assert_eq!(UiScalePercent::new(125).unwrap().factor(), 1.25);
        assert!(CacheLimitMb::new(CacheLimitMb::MAX + 1).is_err());
        assert!(CacheLimitMb::new(0).unwrap().is_disabled());
        assert_eq!(CacheLimitMb::DEFAULT.bytes(), 256 * 1024 * 1024);
        // validate() catches post-construction mutation.
        let mut prefs = Preferences::default();
        prefs.playback.quality_cap = QualityCap::MaxHeight(10);
        assert!(prefs.validate().is_err());
    }

    #[test]
    fn legacy_ten_field_blob_migrates_every_key() {
        // The exact pre-shave blob shape the app once persisted.
        let legacy: LegacyPreferences = serde_json::from_str(
            r#"{
                "compact_sidebar": true,
                "reduce_motion": true,
                "show_sample_artwork": false,
                "autoplay_next_episode": false,
                "resume_where_left_off": false,
                "hardware_decoding": false,
                "subtitles_by_default": false,
                "prefer_forced_subtitles": false,
                "anonymous_diagnostics": true,
                "clear_history_on_exit": true,
                "onboarding_seen": true
            }"#,
        )
        .unwrap();
        let outcome = Preferences::migrate_legacy(legacy);
        let prefs = &outcome.preferences;
        assert_eq!(prefs.version(), PREFERENCES_VERSION);
        assert!(prefs.appearance.compact_sidebar);
        assert!(prefs.appearance.reduce_motion);
        assert!(!prefs.playback.autoplay_next_episode);
        assert!(!prefs.playback.resume_where_left_off);
        assert_eq!(prefs.performance.hardware_decoding, HardwareDecoding::Off);
        assert_eq!(prefs.languages.subtitles, SubtitlePreference::Off);
        assert!(!prefs.languages.prefer_forced_subtitles);
        assert!(prefs.privacy.anonymous_diagnostics);
        assert!(prefs.privacy.clear_history_on_exit);
        // Non-preferences are surfaced, not dropped.
        assert_eq!(outcome.onboarding_seen, Some(true));
        assert_eq!(outcome.show_sample_artwork, Some(false));
        assert!(outcome.dropped_keys.is_empty());
        prefs.validate().unwrap();
    }

    #[test]
    fn legacy_migration_defaults_and_language_precedence() {
        // Empty/absent legacy blob = defaults, nothing surfaced.
        let outcome = Preferences::migrate_legacy(LegacyPreferences::default());
        assert_eq!(outcome.preferences, Preferences::default());
        assert_eq!(outcome.onboarding_seen, None);
        assert!(outcome.dropped_keys.is_empty());

        // Flat language keys + theme string; explicit subtitle
        // language beats subtitles_by_default=false.
        let legacy: LegacyPreferences = serde_json::from_str(
            r#"{
                "theme": "system",
                "hardware_decoding": true,
                "preferred_audio_language": "JA",
                "subtitle_language": "pt-br",
                "subtitles_by_default": false
            }"#,
        )
        .unwrap();
        let prefs = Preferences::migrate_legacy(legacy).preferences;
        assert_eq!(prefs.appearance.theme, ThemePreference::System);
        assert_eq!(prefs.performance.hardware_decoding, HardwareDecoding::Auto);
        assert_eq!(prefs.languages.audio.as_ref().unwrap().as_str(), "ja");
        assert_eq!(
            prefs
                .languages
                .subtitles
                .preferred_language()
                .unwrap()
                .as_str(),
            "pt-BR"
        );

        // Unparseable values fall back and are reported.
        let legacy: LegacyPreferences =
            serde_json::from_str(r#"{"theme":"sepia","preferred_audio_language":"!!"}"#).unwrap();
        let outcome = Preferences::migrate_legacy(legacy);
        assert_eq!(outcome.preferences.appearance.theme, ThemePreference::Dark);
        assert_eq!(outcome.preferences.languages.audio, None);
        assert_eq!(outcome.dropped_keys, ["theme", "preferred_audio_language"]);
    }

    #[test]
    fn erasure_intents_plan_order_and_confirmation() {
        assert!(ErasureIntent::none().is_empty());
        assert!(!ErasureIntent::none().confirmation_required());
        assert!(ErasureIntent::none().plan().is_empty());

        // Cache-only: regenerable, no confirmation, both caches.
        let cache = ErasureIntent::cache();
        assert!(!cache.confirmation_required());
        assert_eq!(
            cache.plan(),
            [ErasureTarget::CachedMetadata, ErasureTarget::ImageCache]
        );
        assert!(!cache.contains(ErasureTarget::AddonTokens));

        // History: watch + search, confirmation required, and
        // tokens/library/preferences untouched.
        let history = ErasureIntent::history();
        assert!(history.confirmation_required());
        assert_eq!(
            history.plan(),
            [ErasureTarget::WatchHistory, ErasureTarget::SearchHistory]
        );

        // Everything: tokens first (secrets gone even if the
        // process dies mid-erasure), caches last.
        let everything = ErasureIntent::everything();
        assert_eq!(everything.plan(), ErasureTarget::ALL);
        assert!(everything.confirmation_required());
        for target in ErasureTarget::ALL {
            assert!(everything.contains(target));
            assert!(!target.label().is_empty());
        }

        // Union dedupes; duplicates in construction collapse.
        let union = ErasureIntent::tokens().union(&ErasureIntent::cache());
        assert_eq!(
            union.plan(),
            [
                ErasureTarget::AddonTokens,
                ErasureTarget::CachedMetadata,
                ErasureTarget::ImageCache
            ]
        );
        let dup =
            ErasureIntent::from_targets([ErasureTarget::ImageCache, ErasureTarget::ImageCache]);
        assert_eq!(dup.plan(), [ErasureTarget::ImageCache]);

        // Serde round-trip (an intent may be queued/persisted).
        let json = serde_json::to_string(&union).unwrap();
        let back: ErasureIntent = serde_json::from_str(&json).unwrap();
        assert_eq!(back, union);

        // clear_history_on_exit bridges to the history intent.
        let privacy = PrivacyPreferences {
            clear_history_on_exit: true,
            ..PrivacyPreferences::default()
        };
        assert_eq!(privacy.on_exit_intent(), Some(ErasureIntent::history()));
    }

    #[test]
    fn core2_flat_typo_and_seq_blobs_are_rejected_not_defaulted() {
        // Legacy flat blob must go through LegacyPreferences.
        assert!(serde_json::from_str::<Preferences>(
            r#"{"compact_sidebar":true,"hardware_decoding":false,"subtitles_by_default":false,"anonymous_diagnostics":true}"#
        ).is_err());
        // Typo'd / unknown top-level section: error, not silent drop.
        assert!(serde_json::from_str::<Preferences>(
            r#"{"version":1,"appearence":{"compact_sidebar":true}}"#
        )
        .is_err());
        assert!(
            serde_json::from_str::<Preferences>(r#"{"version":1,"future_section":{"x":1}}"#)
                .is_err()
        );
        // Positional seq grammar is not the stored shape.
        assert!(serde_json::from_str::<Preferences>("[1]").is_err());
        assert!(serde_json::from_str::<Preferences>(
            r#"[1,{},{"theme":"dark","compact_sidebar":true},{},{},{}]"#
        )
        .is_err());
        // Wrong-typed numbers still reject (float is not an int).
        assert!(serde_json::from_str::<Preferences>(r#"{"version":1.0}"#).is_err());
        assert!(
            serde_json::from_str::<Preferences>(r#"{"appearance":{"ui_scale":125.0}}"#).is_err()
        );
        // The app's from_value path behaves identically.
        let flat = serde_json::json!({"compact_sidebar": true});
        assert!(serde_json::from_value::<Preferences>(flat).is_err());
        let seq = serde_json::json!([1]);
        assert!(serde_json::from_value::<Preferences>(seq).is_err());
        // Duplicate keys still reject.
        assert!(serde_json::from_str::<Preferences>(r#"{"version":1,"version":1}"#).is_err());
        assert!(serde_json::from_str::<Preferences>(
            r#"{"appearance":{"compact_sidebar":true,"compact_sidebar":false}}"#
        )
        .is_err());
    }

    #[test]
    fn core2_unknown_section_fields_survive_resave_bounded() {
        let prefs: Preferences = serde_json::from_str(
            r#"{"version":1,"appearance":{"future_knob":7,"compact_sidebar":true},"privacy":{"future_flag":{"nested":[1,"x",null]}}}"#,
        ).unwrap();
        assert!(prefs.appearance.compact_sidebar);
        let json = serde_json::to_string(&prefs).unwrap();
        assert!(json.contains(r#""future_knob":7"#), "{json}");
        assert!(
            json.contains(r#""future_flag":{"nested":[1,"x",null]}"#),
            "{json}"
        );
        let back: Preferences = serde_json::from_str(&json).unwrap();
        assert_eq!(back, prefs);
        // Unbounded ignored content is rejected, not carried.
        let huge = format!(
            r#"{{"appearance":{{"future_knob":"{}"}}}}"#,
            "x".repeat(100_000)
        );
        assert!(serde_json::from_str::<Preferences>(&huge).is_err());
        let deep = format!(
            r#"{{"appearance":{{"future_knob":{}}}}}"#,
            "[".repeat(200) + &"]".repeat(200)
        );
        assert!(serde_json::from_str::<Preferences>(&deep).is_err());
    }

    #[test]
    fn core2_unknown_enum_variants_fall_back_per_field_and_are_preserved() {
        let prefs: Preferences = serde_json::from_str(
            r#"{"version":1,
                "languages":{"audio":"ja","subtitles":"forced_only"},
                "appearance":{"theme":"light","compact_sidebar":true},
                "playback":{"quality_cap":"adaptive","autoplay_next_episode":false},
                "performance":{"hardware_decoding":"force"},
                "privacy":{"anonymous_diagnostics":true}}"#,
        )
        .unwrap();
        // Only the unknown-variant fields default; siblings survive.
        assert_eq!(prefs.languages.audio.as_ref().unwrap().as_str(), "ja");
        assert_eq!(prefs.languages.subtitles, SubtitlePreference::Automatic);
        assert_eq!(prefs.appearance.theme, ThemePreference::Dark);
        assert!(prefs.appearance.compact_sidebar);
        assert_eq!(prefs.playback.quality_cap, QualityCap::Unlimited);
        assert!(!prefs.playback.autoplay_next_episode);
        assert_eq!(prefs.performance.hardware_decoding, HardwareDecoding::Auto);
        assert!(prefs.privacy.anonymous_diagnostics);
        // Resave preserves the newer build's variants verbatim.
        let json = serde_json::to_string(&prefs).unwrap();
        for needle in [
            r#""theme":"light""#,
            r#""hardware_decoding":"force""#,
            r#""subtitles":"forced_only""#,
            r#""quality_cap":"adaptive""#,
        ] {
            assert!(json.contains(needle), "{needle} missing in {json}");
        }
        // Changing the field supersedes the preserved variant.
        let mut changed = prefs.clone();
        changed.appearance.theme = ThemePreference::System;
        let json = serde_json::to_string(&changed).unwrap();
        assert!(json.contains(r#""theme":"system""#), "{json}");
        assert!(!json.contains("light"), "{json}");
    }

    #[test]
    fn set2_preserved_variant_does_not_resurrect_after_change_away_and_back() {
        let mut prefs: Preferences = serde_json::from_str(
            r#"{"version":1,
                "languages":{"subtitles":"forced_only"},
                "appearance":{"theme":"light"},
                "playback":{"quality_cap":"adaptive"},
                "performance":{"hardware_decoding":"force"}}"#,
        )
        .unwrap();
        assert_eq!(prefs.preserved_fields().count(), 4);

        // Change all four away from the fallback defaults: the
        // resave writes the new values, nothing preserved.
        prefs.languages.subtitles = SubtitlePreference::Off;
        prefs.appearance.theme = ThemePreference::System;
        prefs.playback.quality_cap = QualityCap::capped_at(720).unwrap();
        prefs.performance.hardware_decoding = HardwareDecoding::Off;
        let json = serde_json::to_string(&prefs).unwrap();
        for needle in [
            r#""subtitles":"off""#,
            r#""theme":"system""#,
            r#""quality_cap":{"max_height":720}"#,
            r#""hardware_decoding":"off""#,
        ] {
            assert!(json.contains(needle), "{needle} missing in {json}");
        }
        assert_eq!(prefs.preserved_fields().count(), 0);

        // Explicitly change all four back to the fallback
        // defaults: that choice is what persists — the preserved
        // unknown variants must not resurrect (SET-2).
        prefs.languages.subtitles = SubtitlePreference::Automatic;
        prefs.appearance.theme = ThemePreference::Dark;
        prefs.playback.quality_cap = QualityCap::Unlimited;
        prefs.performance.hardware_decoding = HardwareDecoding::Auto;
        let json = serde_json::to_string(&prefs).unwrap();
        for needle in [
            r#""subtitles":"automatic""#,
            r#""theme":"dark""#,
            r#""quality_cap":"unlimited""#,
            r#""hardware_decoding":"auto""#,
        ] {
            assert!(json.contains(needle), "{needle} missing in {json}");
        }
        for gone in [
            r#""forced_only""#,
            r#""light""#,
            r#""adaptive""#,
            r#""force""#,
        ] {
            assert!(!json.contains(gone), "{gone} resurrected in {json}");
        }
        assert_eq!(prefs.preserved_fields().count(), 0);
        // And a reload of the resaved blob is clean defaults.
        let back: Preferences = serde_json::from_str(&json).unwrap();
        assert_eq!(back.preserved_fields().count(), 0);
    }

    #[test]
    fn set2_explicit_setters_drop_preserved_variant_immediately() {
        // No intermediate resave/observation between away and
        // back: the setter itself records the user's change.
        let mut prefs: Preferences = serde_json::from_str(
            r#"{"version":1,"appearance":{"theme":"light"},
                "languages":{"subtitles":"forced_only"}}"#,
        )
        .unwrap();
        prefs.set_theme(ThemePreference::System);
        prefs.appearance.theme = ThemePreference::Dark;
        let prefs = prefs.with_subtitle_preference(SubtitlePreference::Automatic);
        let json = serde_json::to_string(&prefs).unwrap();
        assert!(json.contains(r#""theme":"dark""#), "{json}");
        assert!(json.contains(r#""subtitles":"automatic""#), "{json}");
        assert!(!json.contains("light"), "{json}");
        assert!(!json.contains("forced_only"), "{json}");
        assert_eq!(prefs.preserved_fields().count(), 0);
    }

    #[test]
    fn set6_legacy_wrong_typed_and_unknown_keys_drop_per_field() {
        // One wrong-typed field and one unknown key must not
        // kill the migration or vanish unreported (SET-6).
        let legacy: LegacyPreferences = serde_json::from_str(
            r#"{"compact_sidebar":"yes","reduce_motion":true,
                "onboarding_seen":true,"future_knob":80}"#,
        )
        .unwrap();
        let outcome = Preferences::migrate_legacy(legacy);
        assert!(outcome.preferences.appearance.reduce_motion);
        assert!(!outcome.preferences.appearance.compact_sidebar);
        assert_eq!(outcome.onboarding_seen, Some(true));
        assert_eq!(outcome.dropped_keys, ["compact_sidebar", "future_knob"]);

        // String hardware_decoding (typed-blob spelling in a
        // legacy blob) drops alone; siblings still migrate.
        let legacy: LegacyPreferences =
            serde_json::from_str(r#"{"hardware_decoding":"auto","compact_sidebar":true}"#).unwrap();
        let outcome = Preferences::migrate_legacy(legacy);
        assert!(outcome.preferences.appearance.compact_sidebar);
        assert_eq!(
            outcome.preferences.performance.hardware_decoding,
            HardwareDecoding::Auto
        );
        assert_eq!(outcome.dropped_keys, ["hardware_decoding"]);

        // Unknown keys that look like typed preferences are
        // reported, not silently defaulted.
        let legacy: LegacyPreferences =
            serde_json::from_str(r#"{"quality_cap":"adaptive","reduce_motion":true}"#).unwrap();
        let outcome = Preferences::migrate_legacy(legacy);
        assert!(outcome.preferences.appearance.reduce_motion);
        assert_eq!(outcome.dropped_keys, ["quality_cap"]);
    }

    #[test]
    fn set6_legacy_alias_and_duplicate_keys_are_tolerant() {
        // Canonical key and its alias both present: canonical
        // wins, the alias is reported instead of failing the
        // whole deserialize with duplicate-field.
        let legacy: LegacyPreferences = serde_json::from_str(
            r#"{"audio_language":"fr","preferred_audio_language":"ja",
                "reduce_motion":true}"#,
        )
        .unwrap();
        let outcome = Preferences::migrate_legacy(legacy);
        assert_eq!(
            outcome
                .preferences
                .languages
                .audio
                .as_ref()
                .unwrap()
                .as_str(),
            "ja"
        );
        assert!(outcome.preferences.appearance.reduce_motion);
        assert_eq!(outcome.dropped_keys, ["audio_language"]);

        // Alias alone still works and reports nothing.
        let legacy: LegacyPreferences =
            serde_json::from_str(r#"{"subtitle_language":"pt-br"}"#).unwrap();
        let outcome = Preferences::migrate_legacy(legacy);
        assert_eq!(
            outcome
                .preferences
                .languages
                .subtitles
                .preferred_language()
                .unwrap()
                .as_str(),
            "pt-BR"
        );
        assert!(outcome.dropped_keys.is_empty());

        // A repeated key keeps the first value and reports the
        // repeat; a null is absent, not dropped, and does not
        // block a later real value.
        let legacy: LegacyPreferences = serde_json::from_str(
            r#"{"compact_sidebar":null,"compact_sidebar":true,
                "reduce_motion":true,"reduce_motion":false}"#,
        )
        .unwrap();
        let outcome = Preferences::migrate_legacy(legacy);
        assert!(outcome.preferences.appearance.compact_sidebar);
        assert!(outcome.preferences.appearance.reduce_motion);
        assert_eq!(outcome.dropped_keys, ["reduce_motion"]);
    }

    #[test]
    fn set1_volume_mute_speed_defaults_round_trip_and_bounds() {
        // Defaults match the player intent defaults: full
        // volume, unmuted, 1x.
        let prefs = Preferences::default();
        assert_eq!(prefs.playback.volume_percent(), 100);
        assert!(!prefs.playback.muted);
        assert_eq!(prefs.playback.speed_multiplier(), 1.0);

        // Set + serialize + reload round-trips exactly; mute is
        // distinct from volume 0 (the stored volume is the
        // unmute restore target).
        let mut prefs = Preferences::default();
        prefs.playback.set_volume_percent(35).unwrap();
        prefs.playback.muted = true;
        prefs.playback.set_speed_multiplier(1.5).unwrap();
        let json = serde_json::to_string(&prefs).unwrap();
        for needle in [r#""volume":35"#, r#""muted":true"#, r#""speed":1.5"#] {
            assert!(json.contains(needle), "{needle} missing in {json}");
        }
        let back: Preferences = serde_json::from_str(&json).unwrap();
        assert_eq!(back, prefs);
        assert_eq!(back.playback.volume_percent(), 35);

        // A partial/older blob without the fields defaults them;
        // an integer speed is a valid multiplier.
        let partial: Preferences =
            serde_json::from_str(r#"{"playback":{"autoplay_next_episode":false}}"#).unwrap();
        assert_eq!(partial.playback.volume_percent(), 100);
        assert!(!partial.playback.muted);
        assert_eq!(partial.playback.speed_multiplier(), 1.0);
        let fast: Preferences = serde_json::from_str(r#"{"playback":{"speed":2}}"#).unwrap();
        assert_eq!(fast.playback.speed_multiplier(), 2.0);

        // Out-of-range / wrong-typed values reject the blob
        // (fail-closed, like ui_scale), and the setters agree.
        for blob in [
            r#"{"playback":{"volume":101}}"#,
            r#"{"playback":{"volume":-1}}"#,
            r#"{"playback":{"volume":35.5}}"#,
            r#"{"playback":{"muted":"yes"}}"#,
            r#"{"playback":{"speed":0}}"#,
            r#"{"playback":{"speed":4.5}}"#,
            r#"{"playback":{"speed":"fast"}}"#,
        ] {
            assert!(serde_json::from_str::<Preferences>(blob).is_err(), "{blob}");
        }
        let mut playback = PlaybackPreferences::default();
        assert!(playback.set_volume_percent(101).is_err());
        assert!(playback.set_speed_multiplier(f64::NAN).is_err());
        assert!(playback.set_speed_multiplier(0.1).is_err());
        // Failed setters leave the previous value untouched.
        assert_eq!(playback.volume_percent(), 100);
        assert_eq!(playback.speed_multiplier(), 1.0);
    }

    #[test]
    fn set1_save_round_trip_preserves_unknown_future_fields() {
        // The save path SET-1 wires: load a blob carrying
        // fields/variants this build does not understand, change
        // a known field, resave — the unknown content survives
        // verbatim beside the new value.
        let mut prefs: Preferences = serde_json::from_str(
            r#"{"version":1,
                "languages":{"audio":"ja","subtitles":{"preferred":"en"}},
                "playback":{"volume":40,"muted":true,"speed":1.25,
                            "autoplay_next_episode":false,
                            "future_knob":{"nested":[1,"x"]}},
                "appearance":{"theme":"light"}}"#,
        )
        .unwrap();
        prefs.playback.set_volume_percent(55).unwrap();
        prefs.playback.autoplay_next_episode = true;
        let json = serde_json::to_string(&prefs).unwrap();
        for needle in [
            r#""volume":55"#,
            r#""muted":true"#,
            r#""speed":1.25"#,
            r#""autoplay_next_episode":true"#,
            r#""future_knob":{"nested":[1,"x"]}"#,
            r#""theme":"light""#,
            r#""audio":"ja""#,
            r#""subtitles":{"preferred":"en"}"#,
        ] {
            assert!(json.contains(needle), "{needle} missing in {json}");
        }
        let back: Preferences = serde_json::from_str(&json).unwrap();
        assert_eq!(back, prefs);
    }

    #[test]
    fn set1_corrupt_blob_quarantines_instead_of_being_overwritten() {
        // Decode is the app's job (core does no I/O and has no
        // JSON dependency); core owns the semantics of the
        // outcome. A blob this build cannot read — corrupt or
        // from a newer version — is quarantined verbatim, the
        // session runs on defaults, and a save must copy the raw
        // blob to the quarantine key before overwriting.
        let raw = serde_json::json!({"version": 99, "playback": {"volume": 10}});
        let load = Preferences::load_stored_value(Some(raw.clone()), |value| {
            serde_json::from_value::<Preferences>(value.clone()).map_err(|e| e.to_string())
        });
        assert!(load.is_quarantined());
        assert!(!load.is_absent());
        assert_eq!(load.session_preferences(), Preferences::default());
        let quarantine = load.quarantine().unwrap();
        assert_eq!(quarantine.raw(), &raw);
        assert!(!quarantine.reason().is_empty());
        assert_eq!(quarantine.key(), PREFERENCES_QUARANTINE_SETTINGS_KEY);
        assert_ne!(quarantine.key(), PREFERENCES_SETTINGS_KEY);

        // Saving over a quarantined blob plans the quarantine
        // copy first; the raw value is carried in the plan.
        let plan = Preferences::default().plan_save(load).unwrap();
        assert_eq!(plan.preferences_key(), PREFERENCES_SETTINGS_KEY);
        let planned = plan.quarantine().unwrap();
        assert_eq!(planned.raw(), &raw);
        assert_eq!(planned.key(), PREFERENCES_QUARANTINE_SETTINGS_KEY);

        // Absent and cleanly-loaded blobs save with no
        // quarantine step, and stay distinguishable.
        let absent = Preferences::load_stored_value(None::<serde_json::Value>, |_| {
            unreachable!("no blob, no decode")
        });
        assert!(absent.is_absent());
        assert_eq!(absent.session_preferences(), Preferences::default());
        assert!(Preferences::default()
            .plan_save(absent)
            .unwrap()
            .quarantine()
            .is_none());

        let stored = serde_json::to_value(Preferences::default()).unwrap();
        let loaded = Preferences::load_stored_value(Some(stored), |value| {
            serde_json::from_value::<Preferences>(value.clone()).map_err(|e| e.to_string())
        });
        assert!(loaded.is_loaded());
        assert!(Preferences::default()
            .plan_save(loaded)
            .unwrap()
            .quarantine()
            .is_none());
    }

    #[test]
    fn set1_legacy_volume_mute_speed_migrate_or_drop_reported() {
        let legacy: LegacyPreferences =
            serde_json::from_str(r#"{"volume":80,"muted":true,"speed":1.5}"#).unwrap();
        let outcome = Preferences::migrate_legacy(legacy);
        assert_eq!(outcome.preferences.playback.volume_percent(), 80);
        assert!(outcome.preferences.playback.muted);
        assert_eq!(outcome.preferences.playback.speed_multiplier(), 1.5);
        assert!(outcome.dropped_keys.is_empty());

        // Wrong-typed / out-of-range legacy values drop alone
        // and are reported; siblings still migrate.
        let legacy: LegacyPreferences =
            serde_json::from_str(r#"{"volume":900,"muted":"yes","speed":99,"reduce_motion":true}"#)
                .unwrap();
        let outcome = Preferences::migrate_legacy(legacy);
        assert!(outcome.preferences.appearance.reduce_motion);
        assert_eq!(outcome.preferences.playback.volume_percent(), 100);
        assert!(!outcome.preferences.playback.muted);
        assert_eq!(outcome.preferences.playback.speed_multiplier(), 1.0);
        assert_eq!(outcome.dropped_keys, ["volume", "muted", "speed"]);
    }
}
