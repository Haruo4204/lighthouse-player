//! Distribution backend model (BACKLOG #10): portable-mode detection,
//! data-directory resolution order, update channel / version comparison,
//! and the no-admin install invariants.
//!
//! This crate does no I/O, so nothing here touches the filesystem, the
//! registry, or the network. The app layer gathers the facts (where the
//! exe lives, whether the marker file is really there, whether the
//! portable data folder accepted a write probe, what `%APPDATA%` resolved
//! to, what the signed update manifest offered) and this module turns
//! those facts into decisions. That split is deliberate: every rule below
//! is unit-testable on any OS, and the Windows-only probing stays in one
//! place in `cinema-app` when it is wired up.
//!
//! Governing design: `docs/PACKAGING.md` §1 (two artifacts, one staged
//! payload), §4 (portable zip + `portable.txt` marker), §8 (update
//! channel, trust chain, anti-rollback), §10.1 (Windows verification
//! checklist). Evidence/design note:
//! `docs/audit/evidence/distribution-backend.md`.
//!
//! # Portable-mode detection contract
//!
//! Portable mode is on **iff** a regular file named [`PORTABLE_MARKER_FILE`]
//! sits **beside the executable** (same directory as `current_exe()`),
//! which is exactly the layout `Package-Portable.ps1` produces. The
//! marker's *contents are ignored* — presence is the whole signal, so an
//! empty file is canonical and a future contents format stays compatible.
//! A *directory* named `portable.txt` does not count (the probe must
//! report a regular file; a symlink to a regular file counts, since
//! contents are never read). Detection never looks at the current working
//! directory, parent directories, or the data directory: a stray marker
//! elsewhere must not flip an installed copy into portable mode. On
//! Windows the filesystem is case-insensitive, so `Portable.TXT` matches
//! naturally through the probe; no case folding is done here.
//!
//! Mode is a property of the *install*, not of where data ended up: an
//! env-override data dir or a read-only portable folder changes the data
//! source, never the mode — so update policy (notify-only in portable)
//! and the no-registry/no-shortcut rule follow the marker, not the data
//! path.
//!
//! # Data-directory resolution order
//!
//! [`resolve_data_dir`] applies, first match wins:
//!
//! 1. **Env override** ([`DATA_DIR_ENV_VAR`], set and non-empty): explicit
//!    operator/test intent beats everything, including the portable
//!    marker. Taken verbatim (existing `persistence.rs` behaviour); the
//!    caller should absolutize it before use.
//! 2. **Portable** (marker present): `<exe dir>/data`
//!    ([`PORTABLE_DATA_DIR_NAME`]) when the app's write probe succeeded.
//!    If the exe dir is unknown or the probe failed (read-only media,
//!    `Program Files` extraction, locked-down folder), fall back to the
//!    per-user directory **with a mandatory visible notice**
//!    ([`DataDirResolution::notice_required`]) — never crash, never
//!    silently write somewhere the user did not choose, never guess the
//!    current working directory.
//! 3. **Per-user platform directory** supplied by the caller (Windows
//!    `%APPDATA%\ChezHaruoCinema` today; the config/cache split proposed
//!    in PACKAGING §1 is an M8 decision this module does not pre-empt).
//! 4. **Nothing**: `path == None`. The app runs with in-memory defaults
//!    plus an error banner (existing `open_app_database` failure policy);
//!    it must not invent a fallback location.
//!
//! # Updates
//!
//! Channels are `stable` (default) and `beta` (opt-in only), one
//! `releases.{channel}.json` feed each (PACKAGING §8). [`AppVersion`] is
//! strict SemVer core + prerelease (build metadata is accepted and
//! ignored for ordering, per SemVer). [`evaluate_update`] encodes:
//! anti-rollback (a candidate `<=` current is never an update; a signed
//! `rollback_to` is a separate, explicit path, not this function),
//! stable never offers prereleases, beta offers both, a blocked version
//! is never offered, and `min_supported_version` marks an update urgent
//! rather than optional. Apply policy follows the install mode: installed
//! copies apply via Velopack on restart, portable copies are
//! **notify-only** (link to the new zip; manual upgrade = extract over,
//! keep `data\`).
//!
//! # No-admin invariants
//!
//! Per-user only, no UAC: writes stay under `%LocalAppData%`, `%AppData%`,
//! the user Start Menu, and `HKCU`. Never `Program Files`, `HKLM`,
//! services, drivers, or machine `PATH`. [`classify_windows_write_target`]
//! encodes that as a pure string predicate so packaging/hook code (and
//! tests on Linux) can assert it. Portable mode additionally writes no
//! registry keys and no shortcuts at all.

use std::cmp::Ordering;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Marker file that turns a copy of the app portable when present as a
/// regular file beside the executable. Contents are ignored.
pub const PORTABLE_MARKER_FILE: &str = "portable.txt";

/// Data folder name beside the exe in portable mode (`.\data\`).
pub const PORTABLE_DATA_DIR_NAME: &str = "data";

/// Env override for the data directory (tests / dev / explicit operator
/// choice). Canonical home for the name `cinema-app`'s `persistence.rs`
/// currently defines locally; the app should import this when wiring.
pub const DATA_DIR_ENV_VAR: &str = "CHEZ_HARUO_CINEMA_DATA_DIR";

/// Velopack package id / per-user install folder name under
/// `%LocalAppData%`. Frozen once shipped (PACKAGING §3).
pub const PACKAGE_ID: &str = "ChezHaruoCinema";

/// Minimum seconds between automatic update checks (1×/day, PACKAGING
/// §8). The app adds jitter on top; manual checks ignore this.
pub const UPDATE_CHECK_INTERVAL_SECS: i64 = 24 * 60 * 60;

// ---------------------------------------------------------------------------
// Install mode + data-dir resolution
// ---------------------------------------------------------------------------

/// How this copy of the app was distributed, decided solely by the
/// portable marker beside the exe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallMode {
    /// `portable.txt` beside the exe: data under `.\data\`, notify-only
    /// updates, no registry/shortcut writes.
    Portable,
    /// Velopack per-user install under `%LocalAppData%\ChezHaruoCinema`:
    /// per-user data dir, delta updates applied on restart.
    Installed,
}

impl InstallMode {
    /// The detection contract: portable iff the probe found a regular
    /// marker file beside the exe. The app layer owns the probe
    /// (`exe_dir.join(PORTABLE_MARKER_FILE)` + `is_file()`); it must not
    /// consult the CWD or any parent directory.
    pub fn from_marker_present(marker_is_regular_file_beside_exe: bool) -> Self {
        if marker_is_regular_file_beside_exe {
            InstallMode::Portable
        } else {
            InstallMode::Installed
        }
    }

    pub fn is_portable(self) -> bool {
        matches!(self, InstallMode::Portable)
    }

    /// Portable mode never writes registry keys or shortcuts; file/URL
    /// associations there are opt-in via Settings, never auto-registered
    /// on first run (PACKAGING §4).
    pub fn may_write_registry_or_shortcuts(self) -> bool {
        matches!(self, InstallMode::Installed)
    }
}

/// Facts the app layer gathered about this process's location. All
/// probing (env, `current_exe`, marker stat, write probe, platform
/// per-user dir) happens in the caller; this is the pure input.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DataDirInputs {
    /// Value of [`DATA_DIR_ENV_VAR`], if set. Empty is treated as unset.
    pub env_override: Option<PathBuf>,
    /// Directory containing the executable, if it could be determined.
    pub exe_dir: Option<PathBuf>,
    /// Probe result: a regular file named [`PORTABLE_MARKER_FILE`]
    /// exists in `exe_dir`. Must be `false` when `exe_dir` is `None`.
    pub portable_marker_present: bool,
    /// Probe result: `<exe dir>/data` could be created and written to
    /// (the app attempts `create_dir_all` + a temp-file write, then
    /// removes the temp file). Only consulted in portable mode.
    pub portable_data_writable: bool,
    /// Per-user platform data directory (Windows:
    /// `%APPDATA%\ChezHaruoCinema`), if the platform provided one.
    pub per_user_dir: Option<PathBuf>,
}

/// Which rule in the resolution order produced the data directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataDirSource {
    /// Rule 1: [`DATA_DIR_ENV_VAR`] override.
    EnvOverride,
    /// Rule 2: `<exe dir>/data` in portable mode.
    PortableBesideExe,
    /// Rule 2 fallback: portable marker present but `.\data\` unusable,
    /// so the per-user directory is used and the user must be told.
    PortableFallbackPerUser,
    /// Rule 3: per-user platform directory (installed mode).
    PerUser,
    /// Rule 4: no usable directory; run in-memory with a banner.
    Unavailable,
}

/// Outcome of [`resolve_data_dir`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataDirResolution {
    /// The data directory to use; `None` only for
    /// [`DataDirSource::Unavailable`].
    pub path: Option<PathBuf>,
    pub source: DataDirSource,
    /// Install mode from the marker, independent of `source`: a portable
    /// copy with an env override or a fallback data dir is still
    /// portable for update/registry policy.
    pub mode: InstallMode,
}

impl DataDirResolution {
    /// The user must be shown a visible notice about where data went.
    /// True exactly for the portable read-only fallback: silently
    /// writing to `%APPDATA%` from a portable copy is the failure this
    /// contract exists to prevent (PACKAGING §4).
    pub fn notice_required(&self) -> bool {
        matches!(self.source, DataDirSource::PortableFallbackPerUser)
    }
}

/// Resolve the data directory by the documented order: env override →
/// portable `.\data\` (with noticed per-user fallback) → per-user →
/// unavailable. Pure: no filesystem, env, or OS access.
pub fn resolve_data_dir(inputs: &DataDirInputs) -> DataDirResolution {
    let mode = InstallMode::from_marker_present(inputs.portable_marker_present);

    // Rule 1: explicit override wins over the marker. Empty = unset
    // (matches persistence.rs today).
    if let Some(dir) = &inputs.env_override {
        if !dir.as_os_str().is_empty() {
            return DataDirResolution {
                path: Some(dir.clone()),
                source: DataDirSource::EnvOverride,
                mode,
            };
        }
    }

    // Rule 2: portable marker → .\data\ beside the exe, if usable.
    if mode.is_portable() {
        if let (Some(exe_dir), true) = (&inputs.exe_dir, inputs.portable_data_writable) {
            return DataDirResolution {
                path: Some(exe_dir.join(PORTABLE_DATA_DIR_NAME)),
                source: DataDirSource::PortableBesideExe,
                mode,
            };
        }
        // Marker present but data folder unusable (read-only location or
        // unknown exe dir): per-user fallback, notice mandatory. If even
        // that is missing, unavailable — still portable mode.
        return match &inputs.per_user_dir {
            Some(dir) => DataDirResolution {
                path: Some(dir.clone()),
                source: DataDirSource::PortableFallbackPerUser,
                mode,
            },
            None => DataDirResolution {
                path: None,
                source: DataDirSource::Unavailable,
                mode,
            },
        };
    }

    // Rules 3–4: installed mode.
    match &inputs.per_user_dir {
        Some(dir) => DataDirResolution {
            path: Some(dir.clone()),
            source: DataDirSource::PerUser,
            mode,
        },
        None => DataDirResolution {
            path: None,
            source: DataDirSource::Unavailable,
            mode,
        },
    }
}

// ---------------------------------------------------------------------------
// Version + update channel
// ---------------------------------------------------------------------------

/// Longest accepted version string. Manifests are signed, but a bounded
/// parse keeps a hostile/corrupt feed from making the client chew on
/// unbounded input.
pub const MAX_VERSION_CHARS: usize = 64;

/// A strict SemVer version: `MAJOR.MINOR.PATCH[-prerelease][+build]`.
/// Build metadata is parsed and dropped (SemVer: ignored for ordering
/// and equality). A leading `v` is *not* accepted — the manifest and
/// `Cargo.toml` carry bare versions; accepting two spellings of the
/// same version is how compare bugs start.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AppVersion {
    major: u32,
    minor: u32,
    patch: u32,
    /// Dot-separated prerelease identifiers; empty = release build.
    prerelease: Vec<String>,
}

/// Why a version string was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionParseError {
    Empty,
    TooLong,
    /// Not exactly three numeric core components.
    BadCore,
    /// Numeric component with a leading zero, or out of `u32` range.
    BadNumber,
    /// Empty/illegal prerelease or build identifier.
    BadIdentifier,
}

impl fmt::Display for VersionParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self {
            VersionParseError::Empty => "version is empty",
            VersionParseError::TooLong => "version is too long",
            VersionParseError::BadCore => "version core is not MAJOR.MINOR.PATCH",
            VersionParseError::BadNumber => "version number has a leading zero or overflows",
            VersionParseError::BadIdentifier => {
                "version has an invalid prerelease/build identifier"
            }
        };
        f.write_str(msg)
    }
}

impl std::error::Error for VersionParseError {}

fn parse_core_number(s: &str) -> Result<u32, VersionParseError> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(VersionParseError::BadCore);
    }
    if s.len() > 1 && s.starts_with('0') {
        return Err(VersionParseError::BadNumber);
    }
    s.parse::<u32>().map_err(|_| VersionParseError::BadNumber)
}

fn valid_identifier(s: &str, numeric_leading_zero_ok: bool) -> bool {
    if s.is_empty() {
        return false;
    }
    if !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return false;
    }
    // Numeric prerelease identifiers must not have leading zeros
    // (SemVer §9); build identifiers may (§10).
    if !numeric_leading_zero_ok
        && s.len() > 1
        && s.starts_with('0')
        && s.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    true
}

impl AppVersion {
    pub fn parse(s: &str) -> Result<Self, VersionParseError> {
        if s.is_empty() {
            return Err(VersionParseError::Empty);
        }
        if s.chars().count() > MAX_VERSION_CHARS {
            return Err(VersionParseError::TooLong);
        }
        // Split build metadata first: it may itself contain '-'.
        let (before_build, build) = match s.split_once('+') {
            Some((head, build)) => (head, Some(build)),
            None => (s, None),
        };
        if let Some(build) = build {
            if !build.split('.').all(|id| valid_identifier(id, true)) {
                return Err(VersionParseError::BadIdentifier);
            }
        }
        let (core, prerelease) = match before_build.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (before_build, None),
        };
        let mut parts = core.split('.');
        let (major, minor, patch) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(a), Some(b), Some(c), None) => (
                parse_core_number(a)?,
                parse_core_number(b)?,
                parse_core_number(c)?,
            ),
            _ => return Err(VersionParseError::BadCore),
        };
        let prerelease = match prerelease {
            None => Vec::new(),
            Some(pre) => {
                let ids: Vec<String> = pre.split('.').map(str::to_owned).collect();
                if !ids.iter().all(|id| valid_identifier(id, false)) {
                    return Err(VersionParseError::BadIdentifier);
                }
                ids
            }
        };
        Ok(AppVersion {
            major,
            minor,
            patch,
            prerelease,
        })
    }

    pub fn major(&self) -> u32 {
        self.major
    }
    pub fn minor(&self) -> u32 {
        self.minor
    }
    pub fn patch(&self) -> u32 {
        self.patch
    }
    pub fn is_prerelease(&self) -> bool {
        !self.prerelease.is_empty()
    }
}

impl fmt::Display for AppVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.prerelease.is_empty() {
            write!(f, "-{}", self.prerelease.join("."))?;
        }
        Ok(())
    }
}

/// SemVer §11 ordering: core numerically; a release outranks its
/// prereleases; prerelease identifiers compare dot-wise, numeric <
/// alphanumeric, numeric numerically, alphanumeric lexically (ASCII),
/// and a shorter list that is a prefix of a longer one is smaller.
impl Ord for AppVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        let core =
            (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch));
        if core != Ordering::Equal {
            return core;
        }
        match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                for (a, b) in self.prerelease.iter().zip(other.prerelease.iter()) {
                    let ord = cmp_prerelease_id(a, b);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                self.prerelease.len().cmp(&other.prerelease.len())
            }
        }
    }
}

fn cmp_prerelease_id(a: &str, b: &str) -> Ordering {
    let a_num = a.bytes().all(|c| c.is_ascii_digit());
    let b_num = b.bytes().all(|c| c.is_ascii_digit());
    match (a_num, b_num) {
        // No leading zeros (enforced at parse), so length then lexical
        // is numeric order without overflow risk on huge identifiers.
        (true, true) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => a.cmp(b),
    }
}

impl PartialOrd for AppVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Serialize for AppVersion {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for AppVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        AppVersion::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// Update channel. `stable` is the default; `beta` is opt-in only and
/// is the only channel that may offer prerelease builds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Beta,
}

impl UpdateChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            UpdateChannel::Stable => "stable",
            UpdateChannel::Beta => "beta",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "stable" => Some(UpdateChannel::Stable),
            "beta" => Some(UpdateChannel::Beta),
            _ => None,
        }
    }

    /// Velopack feed file name for this channel (PACKAGING §1/§8).
    pub fn feed_file_name(self) -> String {
        format!("releases.{}.json", self.as_str())
    }

    /// Whether this channel may offer `version` at all, before any
    /// comparison with the running build.
    pub fn allows(self, version: &AppVersion) -> bool {
        match self {
            UpdateChannel::Stable => !version.is_prerelease(),
            UpdateChannel::Beta => true,
        }
    }
}

/// How an available update may be applied, by install mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateApplyPolicy {
    /// Installed copy: download in background, prompt "Restart to
    /// update", Velopack swaps versioned folders (never overwrite the
    /// running exe). Never auto-apply mid-playback.
    ApplyOnRestart,
    /// Portable copy: notify + link to the new zip only. No in-place
    /// auto-apply; manual upgrade keeps `data\` (PACKAGING §4).
    NotifyOnlyManual,
}

impl InstallMode {
    pub fn update_apply_policy(self) -> UpdateApplyPolicy {
        match self {
            InstallMode::Installed => UpdateApplyPolicy::ApplyOnRestart,
            InstallMode::Portable => UpdateApplyPolicy::NotifyOnlyManual,
        }
    }
}

/// What the signed manifest offered (the fields this decision needs;
/// signature/hash/publisher verification happens before this is built —
/// PACKAGING §8 trust chain).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateOffer {
    pub version: AppVersion,
    /// Channel the offer was published on. Must match the subscribed
    /// channel; a stable client handed a beta feed is a config/hosting
    /// error, not an update.
    pub channel: UpdateChannel,
    /// Versions that must never be offered (bad-release kill switch).
    pub blocked_versions: Vec<AppVersion>,
    /// Below this, the running build is unsupported: an available
    /// update is urgent, not optional.
    pub min_supported_version: Option<AppVersion>,
}

/// Decision from [`evaluate_update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateDecision {
    /// Offer is the running version (or, on stable, a prerelease the
    /// channel may not offer — see `NotOfferedOnChannel`).
    UpToDate,
    /// A newer, allowed version exists.
    Available {
        version: AppVersion,
        apply: UpdateApplyPolicy,
        /// Running build is below `min_supported_version`.
        urgent: bool,
    },
    /// Candidate is older than the running build. Refused:
    /// anti-rollback. The only way down is an explicit signed
    /// `rollback_to`, which is not evaluated here.
    DowngradeRefused { offered: AppVersion },
    /// Candidate is on the manifest's blocked list.
    Blocked { offered: AppVersion },
    /// Offer does not belong on the subscribed channel (wrong feed, or
    /// a prerelease offered to stable).
    NotOfferedOnChannel { offered: AppVersion },
}

/// Decide whether `offer` is an update for a client running `current`,
/// subscribed to `subscribed`, installed as `mode`. Pure; the caller
/// has already verified the manifest signature, expiry, package hash,
/// and publisher (PACKAGING §8) — this is policy, not trust.
pub fn evaluate_update(
    current: &AppVersion,
    subscribed: UpdateChannel,
    mode: InstallMode,
    offer: &UpdateOffer,
) -> UpdateDecision {
    if offer.channel != subscribed || !subscribed.allows(&offer.version) {
        return UpdateDecision::NotOfferedOnChannel {
            offered: offer.version.clone(),
        };
    }
    if offer.blocked_versions.contains(&offer.version) {
        return UpdateDecision::Blocked {
            offered: offer.version.clone(),
        };
    }
    match offer.version.cmp(current) {
        Ordering::Equal => UpdateDecision::UpToDate,
        Ordering::Less => UpdateDecision::DowngradeRefused {
            offered: offer.version.clone(),
        },
        Ordering::Greater => UpdateDecision::Available {
            version: offer.version.clone(),
            apply: mode.update_apply_policy(),
            urgent: offer
                .min_supported_version
                .as_ref()
                .is_some_and(|min| current < min),
        },
    }
}

/// Whether an automatic update check is due: never checked, or at
/// least [`UPDATE_CHECK_INTERVAL_SECS`] since the last check. A
/// last-check timestamp in the future (clock moved backwards) is not
/// due — waiting is the safe failure for a throttled background check.
/// Manual "Check for updates" bypasses this entirely.
pub fn update_check_due(last_check_secs: Option<i64>, now_secs: i64) -> bool {
    match last_check_secs {
        None => true,
        Some(last) => now_secs.saturating_sub(last) >= UPDATE_CHECK_INTERVAL_SECS,
    }
}

// ---------------------------------------------------------------------------
// No-admin install invariants
// ---------------------------------------------------------------------------

/// Classification of a Windows write target (filesystem path or registry
/// key) against the per-user/no-admin rule. String-based and
/// case-insensitive so it is testable off Windows; the app/installer
/// hook passes the literal target it is about to write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WriteTargetClass {
    /// Under `%LocalAppData%` / `%AppData%` / user Start Menu / `HKCU`:
    /// writable by a standard user, no UAC.
    PerUserAllowed,
    /// Machine-wide location (`Program Files`, `C:\Windows`, `HKLM`, …):
    /// writing here would demand admin. Forbidden for install, update,
    /// and first-run registration alike.
    MachineForbidden,
    /// Neither recognisably per-user nor recognisably machine-wide.
    /// Callers must treat this as *not allowed* until classified —
    /// fail closed, do not write and hope.
    Unknown,
}

/// Classify a Windows filesystem path or registry key. Accepts both
/// `%VAR%`-style and expanded forms for the per-user roots, and
/// `HKCU`/`HKEY_CURRENT_USER` vs `HKLM`/`HKEY_LOCAL_MACHINE` spellings.
///
/// The per-user check is anchored, never substring-based (CORE-1):
/// only `%LocalAppData%`/`%AppData%` (optionally under
/// `%UserProfile%\AppData\…`) or `<drive>:\Users\<name>\AppData\
/// (Local|Roaming|LocalLow)` count, so `D:\Games\Start Menu\…`, UNC
/// shares, and `C:\Foo\Users\…\AppData\Local` do not. Any `..`
/// segment (including the trailing-dot/space spellings Windows
/// strips, e.g. `.. `) or control character anywhere makes the
/// target `Unknown` — traversal out of an allowed prefix into
/// `C:\Windows` is exactly what this gate exists to refuse, and
/// fail-closed `Unknown` is the safe label for it. Verbatim
/// (`\\?\…`) and UNC (`\\server\share\…`) paths are likewise
/// `Unknown`: callers pass the literal target, and neither form is
/// a recognisable per-user root. Note the predicate cannot know the
/// *current* user's name, so any single non-reserved
/// `Users\<name>` profile anchors as per-user; reserved profiles
/// (`Public`, `Default`, service profiles) never do.
pub fn classify_windows_write_target(target: &str) -> WriteTargetClass {
    // Control characters (NUL truncation, escapes) are never part of
    // a legitimate target.
    if target.chars().any(char::is_control) {
        return WriteTargetClass::Unknown;
    }
    let t = target.trim().replace('/', "\\").to_ascii_lowercase();
    if t.is_empty() {
        return WriteTargetClass::Unknown;
    }
    // Segments, collapsing repeated separators. A leading `\\` is a
    // UNC/verbatim prefix: never per-user, never guessed at.
    if t.starts_with("\\\\") {
        return WriteTargetClass::Unknown;
    }
    let segments: Vec<&str> = t.split('\\').filter(|seg| !seg.is_empty()).collect();
    // Traversal anywhere — including `..` with trailing dots/spaces,
    // which Windows strips before resolving — is refused outright.
    if segments
        .iter()
        .any(|seg| seg.trim_end_matches(['.', ' ']).is_empty() && seg.contains(".."))
    {
        return WriteTargetClass::Unknown;
    }
    // Registry hives first: they are unambiguous.
    match segments.first().copied() {
        Some("hkcu" | "hkey_current_user") => return WriteTargetClass::PerUserAllowed,
        Some(
            "hklm"
            | "hkey_local_machine"
            | "hkcr"
            | "hkey_classes_root"
            | "hkey_users"
            | "hkey_current_config",
        ) => return WriteTargetClass::MachineForbidden,
        _ => {}
    }
    // Machine env-var roots.
    if matches!(
        segments.first().copied(),
        Some(
            "%programfiles%"
                | "%programfiles(x86)%"
                | "%programdata%"
                | "%systemroot%"
                | "%windir%"
                | "%allusersprofile%"
                | "%public%"
        )
    ) {
        return WriteTargetClass::MachineForbidden;
    }
    // Per-user env-var roots, anchored at the first segment.
    match segments.first().copied() {
        Some("%localappdata%" | "%appdata%") => return WriteTargetClass::PerUserAllowed,
        Some("%userprofile%")
            if segments.len() >= 3
                && segments[1] == "appdata"
                && matches!(segments[2], "local" | "roaming" | "locallow") =>
        {
            return WriteTargetClass::PerUserAllowed;
        }
        _ => {}
    }
    // Expanded paths must be drive-absolute: `c:\…`. Drive-relative
    // (`c:users\…`) and plain relative paths are Unknown.
    let drive_absolute = t.len() >= 3
        && t.as_bytes()[0].is_ascii_alphabetic()
        && t.as_bytes()[1] == b':'
        && t.as_bytes()[2] == b'\\';
    if !drive_absolute {
        return WriteTargetClass::Unknown;
    }
    // Machine filesystem roots at the drive root.
    if matches!(
        segments.get(1).copied(),
        Some("program files" | "program files (x86)" | "windows" | "programdata")
    ) {
        return WriteTargetClass::MachineForbidden;
    }
    // Anchored per-user profile:
    // `<drive>:\users\<name>\appdata\(local|roaming|locallow)[\…]`
    // (the Start Menu lives under Roaming, so it is covered here;
    // a `Start Menu` folder anywhere else is not per-user).
    const RESERVED_PROFILES: [&str; 8] = [
        "public",
        "default",
        "default user",
        "all users",
        "systemprofile",
        "localservice",
        "networkservice",
        "defaultuser0",
    ];
    if segments.len() >= 5
        && segments[1] == "users"
        && !RESERVED_PROFILES.contains(&segments[2])
        && segments[3] == "appdata"
        && matches!(segments[4], "local" | "roaming" | "locallow")
    {
        return WriteTargetClass::PerUserAllowed;
    }
    WriteTargetClass::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> AppVersion {
        AppVersion::parse(s).unwrap()
    }

    fn inputs() -> DataDirInputs {
        DataDirInputs {
            env_override: None,
            exe_dir: Some(PathBuf::from("/opt/chez")),
            portable_marker_present: false,
            portable_data_writable: true,
            per_user_dir: Some(PathBuf::from("/home/t/.local/share/lighthouse")),
        }
    }

    // -- portable detection + resolution order --------------------------

    #[test]
    fn marker_decides_mode_and_registry_policy() {
        assert_eq!(
            InstallMode::from_marker_present(true),
            InstallMode::Portable
        );
        assert_eq!(
            InstallMode::from_marker_present(false),
            InstallMode::Installed
        );
        assert!(!InstallMode::Portable.may_write_registry_or_shortcuts());
        assert!(InstallMode::Installed.may_write_registry_or_shortcuts());
        assert_eq!(
            InstallMode::Portable.update_apply_policy(),
            UpdateApplyPolicy::NotifyOnlyManual
        );
        assert_eq!(
            InstallMode::Installed.update_apply_policy(),
            UpdateApplyPolicy::ApplyOnRestart
        );
    }

    #[test]
    fn env_override_wins_even_over_portable_marker() {
        let mut i = inputs();
        i.env_override = Some(PathBuf::from("/tmp/override"));
        i.portable_marker_present = true;
        let r = resolve_data_dir(&i);
        assert_eq!(r.path, Some(PathBuf::from("/tmp/override")));
        assert_eq!(r.source, DataDirSource::EnvOverride);
        // Mode still follows the marker: update policy stays notify-only.
        assert_eq!(r.mode, InstallMode::Portable);
        assert!(!r.notice_required());
    }

    #[test]
    fn empty_env_override_is_unset() {
        let mut i = inputs();
        i.env_override = Some(PathBuf::new());
        let r = resolve_data_dir(&i);
        assert_eq!(r.source, DataDirSource::PerUser);
    }

    #[test]
    fn portable_writable_uses_data_beside_exe() {
        let mut i = inputs();
        i.portable_marker_present = true;
        let r = resolve_data_dir(&i);
        assert_eq!(r.path, Some(PathBuf::from("/opt/chez/data")));
        assert_eq!(r.source, DataDirSource::PortableBesideExe);
        assert!(!r.notice_required());
    }

    #[test]
    fn portable_readonly_falls_back_per_user_with_notice() {
        let mut i = inputs();
        i.portable_marker_present = true;
        i.portable_data_writable = false;
        let r = resolve_data_dir(&i);
        assert_eq!(r.source, DataDirSource::PortableFallbackPerUser);
        assert_eq!(r.path, i.per_user_dir);
        assert!(r.notice_required());
        assert_eq!(r.mode, InstallMode::Portable);
    }

    #[test]
    fn portable_without_exe_dir_or_per_user_is_unavailable_not_guessed() {
        let mut i = inputs();
        i.portable_marker_present = true;
        i.exe_dir = None;
        i.per_user_dir = None;
        let r = resolve_data_dir(&i);
        assert_eq!(r.path, None);
        assert_eq!(r.source, DataDirSource::Unavailable);
        assert_eq!(r.mode, InstallMode::Portable);
    }

    #[test]
    fn installed_uses_per_user_then_unavailable() {
        let r = resolve_data_dir(&inputs());
        assert_eq!(r.source, DataDirSource::PerUser);
        assert_eq!(r.mode, InstallMode::Installed);

        let mut i = inputs();
        i.per_user_dir = None;
        let r = resolve_data_dir(&i);
        assert_eq!(r.path, None);
        assert_eq!(r.source, DataDirSource::Unavailable);
    }

    // -- version parse + compare ----------------------------------------

    #[test]
    fn version_parse_accepts_semver_and_drops_build_metadata() {
        assert_eq!(v("0.1.0").to_string(), "0.1.0");
        assert_eq!(v("1.2.3-beta.1").to_string(), "1.2.3-beta.1");
        assert_eq!(v("1.2.3+build.42"), v("1.2.3"));
        assert_eq!(v("1.2.3-rc.1+build"), v("1.2.3-rc.1"));
        assert!(v("1.2.3-beta").is_prerelease());
        assert!(!v("1.2.3").is_prerelease());
    }

    #[test]
    fn version_parse_rejects_non_semver() {
        for bad in [
            "",
            "v1.2.3",
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "1.02.3",
            "1.2.x",
            "1.2.3-",
            "1.2.3-alpha..1",
            "1.2.3-alpha.01",
            "1.2.3-alpha_1",
            "1.2.3+",
            " 1.2.3",
            "1.2.3 ",
            "99999999999999999999.0.0",
        ] {
            assert!(AppVersion::parse(bad).is_err(), "accepted {bad:?}");
        }
        let long = format!("1.2.3-{}", "a".repeat(80));
        assert_eq!(AppVersion::parse(&long), Err(VersionParseError::TooLong));
    }

    #[test]
    fn version_ordering_is_semver() {
        // SemVer §11 example chain.
        let chain = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
        ];
        for pair in chain.windows(2) {
            assert!(v(pair[0]) < v(pair[1]), "{} !< {}", pair[0], pair[1]);
        }
        assert!(v("0.1.0") < v("0.2.0"));
        assert!(v("1.9.9") < v("1.10.0")); // numeric, not lexical
        assert!(v("2.0.0-beta.1") > v("1.9.9"));
        assert_eq!(v("1.2.3"), v("1.2.3"));
    }

    #[test]
    fn version_serde_round_trips_as_string_and_rejects_bad() {
        let json = serde_json::to_string(&v("1.2.3-beta.1")).unwrap();
        assert_eq!(json, "\"1.2.3-beta.1\"");
        let back: AppVersion = serde_json::from_str(&json).unwrap();
        assert_eq!(back, v("1.2.3-beta.1"));
        assert!(serde_json::from_str::<AppVersion>("\"v1.2.3\"").is_err());
    }

    // -- update evaluation ----------------------------------------------

    fn offer(version: &str, channel: UpdateChannel) -> UpdateOffer {
        UpdateOffer {
            version: v(version),
            channel,
            blocked_versions: Vec::new(),
            min_supported_version: None,
        }
    }

    #[test]
    fn newer_stable_is_available_with_mode_policy() {
        let d = evaluate_update(
            &v("0.1.0"),
            UpdateChannel::Stable,
            InstallMode::Installed,
            &offer("0.2.0", UpdateChannel::Stable),
        );
        assert_eq!(
            d,
            UpdateDecision::Available {
                version: v("0.2.0"),
                apply: UpdateApplyPolicy::ApplyOnRestart,
                urgent: false,
            }
        );
        let d = evaluate_update(
            &v("0.1.0"),
            UpdateChannel::Stable,
            InstallMode::Portable,
            &offer("0.2.0", UpdateChannel::Stable),
        );
        assert!(matches!(
            d,
            UpdateDecision::Available {
                apply: UpdateApplyPolicy::NotifyOnlyManual,
                ..
            }
        ));
    }

    #[test]
    fn equal_is_up_to_date_and_older_is_refused_anti_rollback() {
        assert_eq!(
            evaluate_update(
                &v("0.2.0"),
                UpdateChannel::Stable,
                InstallMode::Installed,
                &offer("0.2.0", UpdateChannel::Stable),
            ),
            UpdateDecision::UpToDate
        );
        assert!(matches!(
            evaluate_update(
                &v("0.2.0"),
                UpdateChannel::Stable,
                InstallMode::Installed,
                &offer("0.1.9", UpdateChannel::Stable),
            ),
            UpdateDecision::DowngradeRefused { .. }
        ));
    }

    #[test]
    fn stable_never_offers_prerelease_beta_offers_both() {
        assert!(matches!(
            evaluate_update(
                &v("0.1.0"),
                UpdateChannel::Stable,
                InstallMode::Installed,
                &offer("0.2.0-beta.1", UpdateChannel::Stable),
            ),
            UpdateDecision::NotOfferedOnChannel { .. }
        ));
        assert!(matches!(
            evaluate_update(
                &v("0.1.0"),
                UpdateChannel::Beta,
                InstallMode::Installed,
                &offer("0.2.0-beta.1", UpdateChannel::Beta),
            ),
            UpdateDecision::Available { .. }
        ));
        // Wrong feed for the subscription is never an update.
        assert!(matches!(
            evaluate_update(
                &v("0.1.0"),
                UpdateChannel::Stable,
                InstallMode::Installed,
                &offer("0.2.0", UpdateChannel::Beta),
            ),
            UpdateDecision::NotOfferedOnChannel { .. }
        ));
    }

    #[test]
    fn beta_to_stable_waits_for_stable_to_catch_up() {
        // Running a beta newer than the latest stable: no downgrade.
        assert!(matches!(
            evaluate_update(
                &v("0.2.0-beta.3"),
                UpdateChannel::Stable,
                InstallMode::Installed,
                &offer("0.1.9", UpdateChannel::Stable),
            ),
            UpdateDecision::DowngradeRefused { .. }
        ));
        // The matching stable release is newer than its betas.
        assert!(matches!(
            evaluate_update(
                &v("0.2.0-beta.3"),
                UpdateChannel::Stable,
                InstallMode::Installed,
                &offer("0.2.0", UpdateChannel::Stable),
            ),
            UpdateDecision::Available { .. }
        ));
    }

    #[test]
    fn blocked_and_min_supported() {
        let mut o = offer("0.2.0", UpdateChannel::Stable);
        o.blocked_versions = vec![v("0.2.0")];
        assert!(matches!(
            evaluate_update(
                &v("0.1.0"),
                UpdateChannel::Stable,
                InstallMode::Installed,
                &o,
            ),
            UpdateDecision::Blocked { .. }
        ));

        let mut o = offer("0.3.0", UpdateChannel::Stable);
        o.min_supported_version = Some(v("0.2.0"));
        assert!(matches!(
            evaluate_update(
                &v("0.1.0"),
                UpdateChannel::Stable,
                InstallMode::Installed,
                &o,
            ),
            UpdateDecision::Available { urgent: true, .. }
        ));
        assert!(matches!(
            evaluate_update(
                &v("0.2.5"),
                UpdateChannel::Stable,
                InstallMode::Installed,
                &o,
            ),
            UpdateDecision::Available { urgent: false, .. }
        ));
    }

    #[test]
    fn channel_names_and_feeds() {
        assert_eq!(UpdateChannel::default(), UpdateChannel::Stable);
        assert_eq!(UpdateChannel::parse("beta"), Some(UpdateChannel::Beta));
        assert_eq!(UpdateChannel::parse("nightly"), None);
        assert_eq!(
            UpdateChannel::Stable.feed_file_name(),
            "releases.stable.json"
        );
        assert_eq!(UpdateChannel::Beta.feed_file_name(), "releases.beta.json");
    }

    #[test]
    fn update_check_throttle() {
        assert!(update_check_due(None, 1_000));
        assert!(!update_check_due(Some(1_000), 1_000 + 3_600));
        assert!(update_check_due(
            Some(1_000),
            1_000 + UPDATE_CHECK_INTERVAL_SECS
        ));
        // Clock moved backwards: not due, no panic/overflow.
        assert!(!update_check_due(Some(2_000), 1_000));
        assert!(update_check_due(Some(i64::MIN), i64::MAX));
    }

    // -- no-admin invariants --------------------------------------------

    #[test]
    fn write_target_classification() {
        for allowed in [
            r"%LocalAppData%\ChezHaruoCinema",
            r"%AppData%\ChezHaruoCinema\cinema.db",
            r"C:\Users\alex\AppData\Local\ChezHaruoCinema\app-0.2.0",
            r"C:\Users\alex\AppData\Roaming\ChezHaruoCinema",
            r"C:\Users\alex\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\Lighthouse.lnk",
            r"HKCU\Software\Classes\lighthouse",
            r"HKEY_CURRENT_USER\Software\ChezHaruoCinema",
        ] {
            assert_eq!(
                classify_windows_write_target(allowed),
                WriteTargetClass::PerUserAllowed,
                "{allowed}"
            );
        }
        for forbidden in [
            r"C:\Program Files\ChezHaruoCinema",
            r"C:\Program Files (x86)\ChezHaruoCinema\lighthouse.exe",
            r"D:\Windows\System32\evil.dll",
            r"C:\ProgramData\ChezHaruoCinema",
            r"HKLM\Software\ChezHaruoCinema",
            r"HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Services\x",
            r"HKEY_CLASSES_ROOT\lighthouse",
        ] {
            assert_eq!(
                classify_windows_write_target(forbidden),
                WriteTargetClass::MachineForbidden,
                "{forbidden}"
            );
        }
        for unknown in [
            "",
            r"C:\ChezHaruoCinema",
            r"D:\Games\ChezHaruoCinema",
            "relative\\path",
        ] {
            assert_eq!(
                classify_windows_write_target(unknown),
                WriteTargetClass::Unknown,
                "{unknown}"
            );
        }
    }

    #[test]
    fn write_target_traversal_and_unanchored_roots_are_not_per_user() {
        // CORE-1: `..` must never launder a machine path through an
        // allowed prefix, and per-user roots must be anchored.
        for target in [
            r"C:\Users\alex\AppData\Local\..\..\..\Windows\System32\evil.dll",
            r"C:\Users\alex\AppData\Local\Chez\..\..\..\..\Windows\System32\evil.dll",
            r"C:\Users\alex\AppData\Roaming\..\..\..\Windows\System32\evil.dll",
            r"%LocalAppData%\..\..\Windows\System32\evil.dll",
            r"%LocalAppData%\Chez\..\..\..\Windows\System32\evil.dll",
            r"%AppData%\..\..\evil",
            r"C:\Users\alex\AppData\Local\.. \.. \Windows\evil.dll",
            r"D:\Games\Start Menu\Programs\evil.lnk",
            r"\\server\share\AppData\Local\ChezHaruoCinema",
            r"\\server\share\Start Menu\Programs\evil.lnk",
            r"C:\Users\Public\AppData\Local\Chez",
            r"C:\Users\Default\AppData\Roaming\Chez",
            r"\\?\C:\Users\alex\AppData\Local\Chez",
            "%LocalAppData%\\Chez\u{0}evil",
            r"C:\Foo\Users\alex\AppData\Local\Chez",
            r"Users\alex\AppData\Local\Chez",
            r"C:Users\alex\AppData\Local\Chez",
            r"%LocalAppData%Evil\Chez",
            r"HKCU\..\HKLM\Software\Chez",
        ] {
            assert_ne!(
                classify_windows_write_target(target),
                WriteTargetClass::PerUserAllowed,
                "{target:?} must not be per-user allowed"
            );
        }
        // Anchored forms still allowed, incl. LocalLow and the real
        // per-user Start Menu under Roaming.
        for target in [
            r"C:\Users\alex\AppData\LocalLow\Chez",
            r"%LocalAppData%",
            r"%AppData%\Microsoft\Windows\Start Menu\Programs\Chez.lnk",
        ] {
            assert_eq!(
                classify_windows_write_target(target),
                WriteTargetClass::PerUserAllowed,
                "{target}"
            );
        }
    }
}
