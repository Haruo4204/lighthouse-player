//! Onboarding / empty-state backend data (BACKLOG #6).
//!
//! The app layer owns rendering and I/O; this module is the shared,
//! deterministic vocabulary behind it:
//!
//! - **First-run journey** — [`OnboardingRecord`] is the persisted
//!   state (not started / in progress at a step / finished, and
//!   how), [`decide_onboarding`] is the single startup decision,
//!   and the record's transition methods are the only legal moves.
//! - **First-addon guidance** — [`first_addon_guidance`] describes
//!   the real install path (manifest link → permission review →
//!   catalogs appear) as data. Lighthouse bundles and recommends **no**
//!   source; guidance never pre-fills or names one, and it stops
//!   being offered once an extension exists.
//! - **Empty-state actions** — [`empty_state_for`] maps each
//!   section plus the facts the app already knows (extensions
//!   installed? items present? a filter/search narrowing?) to the
//!   honest empty state for that section: title, body, one primary
//!   action, at most one secondary. A section with content, and
//!   Settings (which is never empty), yield `None`.
//!
//! # Persistence contract (app/db layers)
//!
//! Store the serialized [`OnboardingRecord`] under
//! [`ONBOARDING_SETTINGS_KEY`] in `app_settings`, like
//! [`crate::Preferences`]. Persist after **every** transition
//! (begin, step change, finish, silent completion) so a crash
//! mid-journey resumes at the stored step instead of restarting
//! or, worse, re-nagging a finished user. Timestamps are Unix
//! seconds supplied by the caller; this crate reads no clock.
//!
//! The legacy flat `settings.onboarding_seen: bool` migrates via
//! [`OnboardingRecord::from_legacy_seen`]: `true` becomes a
//! finished record ([`CompletionKind::LegacySeen`], no timestamp —
//! the old flag never recorded one, and inventing one would be a
//! lie), `false` becomes not-started and the normal decision
//! applies (including silent completion for an existing setup).
//!
//! A blob whose `version` is newer than [`ONBOARDING_VERSION`] is
//! rejected on deserialize rather than loaded-and-resaved with
//! unknown fields stripped: downgrading must not destroy a newer
//! build's record. Every invariant is re-checked on deserialize,
//! since stored data is untrusted input. An *incomplete* blob
//! (missing `version` or `state`) is likewise rejected, never
//! defaulted to not-started: defaulting would fail open to "new
//! user" and let startup silently complete over whatever was
//! stored. When the stored settings/record cannot be read at
//! all, the caller sets [`SetupFacts::stored_state_unreadable`]
//! and [`decide_onboarding`] suppresses onboarding without
//! showing it, completing it, or authorizing any write of
//! defaults over the unreadable blob; a readable in-progress
//! record keeps its resume step untouched.
//!
//! # Honesty contract
//!
//! No account, nothing required, skippable in one action from any
//! step, and never shown to a returning user. An existing setup
//! (any extension, library item, manual or smart collection,
//! progress/history record, or download)
//! is proof of a prior run even when no record exists yet — the
//! decision is then silent completion, not a welcome screen
//! blocking Home. Without a database the record cannot persist,
//! so onboarding is suppressed entirely rather than nagging on
//! every launch.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{ValidationError, ValidationResult};

/// `app_settings` key the serialized [`OnboardingRecord`] lives
/// under. Distinct from the legacy flat blob's `settings` key so
/// migration can read the old value, write this one, and only
/// then drop the old flag.
pub const ONBOARDING_SETTINGS_KEY: &str = "onboarding";

/// Current [`OnboardingRecord`] schema version. Bump only for a
/// shape change that defaults/aliases cannot absorb.
pub const ONBOARDING_VERSION: u32 = 1;

// ---------------------------------------------------------------------------
// Facts the app already knows
// ---------------------------------------------------------------------------

/// Setup facts read from the database at startup. Counts, not
/// booleans, so callers pass what queries already return and the
/// thresholds live here in one place.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct SetupFacts {
    /// Whether the database opened. `false` suppresses
    /// onboarding entirely (the seen state could not persist).
    pub database_available: bool,
    /// Whether the stored settings/onboarding state exists but
    /// could not be read (corrupt, incomplete, or written by a
    /// newer build). `true` suppresses onboarding entirely and
    /// forbids persisting defaults over the unreadable blob:
    /// a read failure must never become a write, and must never
    /// mark the journey complete. Distinct from "no record
    /// stored", which is a normal fresh/pre-record install.
    pub stored_state_unreadable: bool,
    /// Installed extensions (addons).
    pub extension_count: u32,
    /// Items saved to the library / watchlist.
    pub library_item_count: u32,
    /// User (manual) collections.
    pub collection_count: u32,
    /// Smart collections. Counted separately from manual
    /// collections: a returning user whose only remaining state
    /// is smart collections is still an existing setup.
    pub smart_collection_count: u32,
    /// Watch-progress records.
    pub progress_record_count: u32,
    /// Watch-history records (including finished-only state
    /// with no progress row left).
    pub history_record_count: u32,
    /// Downloaded titles.
    pub download_count: u32,
}

impl SetupFacts {
    /// Any sign of a prior run. One extension, one saved title,
    /// one manual or smart collection, one progress/history
    /// record, or one download is enough: the user has clearly
    /// been here before, whatever the record says.
    pub fn has_existing_setup(&self) -> bool {
        self.extension_count > 0
            || self.library_item_count > 0
            || self.collection_count > 0
            || self.smart_collection_count > 0
            || self.progress_record_count > 0
            || self.history_record_count > 0
            || self.download_count > 0
    }

    /// Whether at least one extension is installed — the point
    /// where first-addon guidance stops being offered.
    pub fn has_extension(&self) -> bool {
        self.extension_count > 0
    }
}

// ---------------------------------------------------------------------------
// Journey state
// ---------------------------------------------------------------------------

/// One screen of the first-run journey. Two steps, no carousel,
/// no tour: what this is, then how adding a source actually
/// works. Mirrors the app's step vocabulary; the app maps its UI
/// enum to and from these.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnboardingStep {
    /// What Lighthouse is, and that it ships empty on purpose.
    #[default]
    Welcome,
    /// How extension install works, before the handoff to the
    /// Extensions screen's real install flow.
    AddSource,
}

impl OnboardingStep {
    /// Every step, in journey order.
    pub const ALL: [OnboardingStep; 2] = [OnboardingStep::Welcome, OnboardingStep::AddSource];

    /// Zero-based position in the journey.
    pub fn index(self) -> usize {
        match self {
            OnboardingStep::Welcome => 0,
            OnboardingStep::AddSource => 1,
        }
    }

    /// Whether this is the final step.
    pub fn is_last(self) -> bool {
        self.index() + 1 == Self::ALL.len()
    }
}

/// How a finished journey ended. Every kind is terminal and
/// first-class — skipping is a valid outcome, not a failure —
/// and none of them ever re-shows onboarding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionKind {
    /// Finished by heading to Extensions to add a source.
    ConfigureExtension,
    /// Finished by choosing to look around the empty app first.
    Explore,
    /// Dismissed outright (Esc / skip) from some step.
    Skipped,
    /// Never shown: an existing setup proved a prior run, so
    /// startup completed onboarding silently.
    ExistingSetup,
    /// Migrated from the legacy `onboarding_seen` flag. Carries
    /// no timestamp, because the flag never recorded one.
    LegacySeen,
}

/// Where the first-run journey stands, as persisted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum JourneyState {
    /// Never begun (or reset for a deliberate re-run from
    /// Settings, which goes through `InProgress` immediately).
    #[default]
    NotStarted,
    /// Begun and not finished; `step` is where a relaunch
    /// resumes.
    InProgress {
        /// Step to resume at.
        step: OnboardingStep,
    },
    /// Terminal. `completed_at_unix_secs` is `None` only for
    /// [`CompletionKind::LegacySeen`].
    Finished {
        /// How the journey ended.
        kind: CompletionKind,
        /// When it ended, Unix seconds (caller-supplied clock).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        completed_at_unix_secs: Option<i64>,
    },
}

impl JourneyState {
    /// Whether the journey is over and must never re-show.
    pub fn is_finished(&self) -> bool {
        matches!(self, JourneyState::Finished { .. })
    }

    fn validate(&self) -> ValidationResult<()> {
        if let JourneyState::Finished {
            kind,
            completed_at_unix_secs,
        } = self
        {
            match (kind, completed_at_unix_secs) {
                (CompletionKind::LegacySeen, None) => Ok(()),
                (CompletionKind::LegacySeen, Some(_)) => Err(ValidationError::OutOfRange {
                    field: "completed_at_unix_secs",
                    value: "legacy completion must not carry a timestamp".to_owned(),
                }),
                (_, None) => Err(ValidationError::OutOfRange {
                    field: "completed_at_unix_secs",
                    value: "finished journey must carry a timestamp".to_owned(),
                }),
                (_, Some(secs)) if *secs < 0 => Err(ValidationError::OutOfRange {
                    field: "completed_at_unix_secs",
                    value: secs.to_string(),
                }),
                (_, Some(_)) => Ok(()),
            }
        } else {
            Ok(())
        }
    }
}

/// An illegal journey transition. Rendering derives its buttons
/// from the current step, so reaching one of these is a bug in
/// the caller, never user error — the record is left unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum OnboardingTransitionError {
    /// `begin`/`advance`/`back`/`finish` on a finished journey.
    /// A deliberate re-run goes through
    /// [`OnboardingRecord::rerun`] instead.
    #[error("onboarding is already finished")]
    AlreadyFinished,
    /// `advance`/`back`/`finish` before `begin`.
    #[error("onboarding has not started")]
    NotStarted,
    /// `back` from the first step, or `advance` past the last
    /// (finishing is `finish`, not an advance off the end).
    #[error("no such step in the onboarding journey")]
    NoSuchStep,
}

/// Convenience alias for transition results.
pub type OnboardingResult<T> = Result<T, OnboardingTransitionError>;

// ---------------------------------------------------------------------------
// The persisted record
// ---------------------------------------------------------------------------

/// The persisted onboarding state. See the module docs for the
/// storage and migration contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "OnboardingRecordWire", into = "OnboardingRecordWire")]
pub struct OnboardingRecord {
    version: u32,
    /// Current journey state.
    pub state: JourneyState,
}

/// Wire shape with **no field defaults**: a stored blob missing
/// `version` or `state` is incomplete/corrupt and must be
/// rejected (the caller then reports
/// [`SetupFacts::stored_state_unreadable`]), never defaulted to
/// a fresh not-started record that startup could silently
/// complete over the original blob.
#[derive(Serialize, Deserialize)]
struct OnboardingRecordWire {
    version: u32,
    state: JourneyState,
}

impl TryFrom<OnboardingRecordWire> for OnboardingRecord {
    type Error = ValidationError;

    fn try_from(wire: OnboardingRecordWire) -> ValidationResult<Self> {
        let record = Self {
            version: wire.version,
            state: wire.state,
        };
        record.validate()?;
        Ok(record)
    }
}

impl From<OnboardingRecord> for OnboardingRecordWire {
    fn from(record: OnboardingRecord) -> Self {
        Self {
            version: record.version,
            state: record.state,
        }
    }
}

impl Default for OnboardingRecord {
    fn default() -> Self {
        Self::new()
    }
}

impl OnboardingRecord {
    /// A fresh, not-started record at the current schema version.
    pub fn new() -> Self {
        Self {
            version: ONBOARDING_VERSION,
            state: JourneyState::NotStarted,
        }
    }

    /// Migrates the legacy flat `onboarding_seen` flag. `true`
    /// is a finished journey with no recorded time; `false` is
    /// not-started, leaving the normal startup decision (show,
    /// or silently complete for an existing setup) to
    /// [`decide_onboarding`].
    pub fn from_legacy_seen(onboarding_seen: bool) -> Self {
        Self {
            version: ONBOARDING_VERSION,
            state: if onboarding_seen {
                JourneyState::Finished {
                    kind: CompletionKind::LegacySeen,
                    completed_at_unix_secs: None,
                }
            } else {
                JourneyState::NotStarted
            },
        }
    }

    /// Schema version of this value (always
    /// [`ONBOARDING_VERSION`] for values this build constructs;
    /// a stored newer version is rejected on deserialize).
    pub fn version(&self) -> u32 {
        self.version
    }

    /// Re-checks every invariant; called on deserialize and
    /// available after mutating the public `state` field.
    pub fn validate(&self) -> ValidationResult<()> {
        if self.version == 0 || self.version > ONBOARDING_VERSION {
            return Err(ValidationError::OutOfRange {
                field: "version",
                value: self.version.to_string(),
            });
        }
        self.state.validate()
    }

    /// Whether the journey is over and must never re-show.
    pub fn is_finished(&self) -> bool {
        self.state.is_finished()
    }

    /// The step to show, when the journey is in progress.
    pub fn current_step(&self) -> Option<OnboardingStep> {
        match self.state {
            JourneyState::InProgress { step } => Some(step),
            _ => None,
        }
    }

    /// Begins the journey at [`OnboardingStep::Welcome`].
    /// Idempotent while in progress (a relaunch resuming the
    /// journey calls this and stays on the stored step); an
    /// error once finished.
    pub fn begin(&mut self) -> OnboardingResult<OnboardingStep> {
        match self.state {
            JourneyState::NotStarted => {
                self.state = JourneyState::InProgress {
                    step: OnboardingStep::Welcome,
                };
                Ok(OnboardingStep::Welcome)
            }
            JourneyState::InProgress { step } => Ok(step),
            JourneyState::Finished { .. } => Err(OnboardingTransitionError::AlreadyFinished),
        }
    }

    /// Moves to the next step. Advancing past the last step is
    /// an error — leaving the journey is [`Self::finish`], so a
    /// completion kind and timestamp are always recorded.
    pub fn advance(&mut self) -> OnboardingResult<OnboardingStep> {
        match self.state {
            JourneyState::NotStarted => Err(OnboardingTransitionError::NotStarted),
            JourneyState::Finished { .. } => Err(OnboardingTransitionError::AlreadyFinished),
            JourneyState::InProgress { step } => {
                let next = OnboardingStep::ALL
                    .get(step.index() + 1)
                    .copied()
                    .ok_or(OnboardingTransitionError::NoSuchStep)?;
                self.state = JourneyState::InProgress { step: next };
                Ok(next)
            }
        }
    }

    /// Moves to the previous step. Back from
    /// [`OnboardingStep::Welcome`] is an error.
    pub fn back(&mut self) -> OnboardingResult<OnboardingStep> {
        match self.state {
            JourneyState::NotStarted => Err(OnboardingTransitionError::NotStarted),
            JourneyState::Finished { .. } => Err(OnboardingTransitionError::AlreadyFinished),
            JourneyState::InProgress { step } => {
                let prev = step
                    .index()
                    .checked_sub(1)
                    .and_then(|i| OnboardingStep::ALL.get(i).copied())
                    .ok_or(OnboardingTransitionError::NoSuchStep)?;
                self.state = JourneyState::InProgress { step: prev };
                Ok(prev)
            }
        }
    }

    /// Ends the journey from any in-progress step — completing,
    /// exploring, and skipping are all this one transition with
    /// different kinds. `kind` must be a user-chosen ending;
    /// [`CompletionKind::ExistingSetup`] belongs to
    /// [`Self::silently_complete`] and
    /// [`CompletionKind::LegacySeen`] to migration, so both are
    /// rejected here as [`OnboardingTransitionError::NoSuchStep`]
    /// (no such user action).
    pub fn finish(
        &mut self,
        kind: CompletionKind,
        now_unix_secs: i64,
    ) -> OnboardingResult<CompletionKind> {
        match self.state {
            JourneyState::NotStarted => Err(OnboardingTransitionError::NotStarted),
            JourneyState::Finished { .. } => Err(OnboardingTransitionError::AlreadyFinished),
            JourneyState::InProgress { .. } => {
                if matches!(
                    kind,
                    CompletionKind::ExistingSetup | CompletionKind::LegacySeen
                ) || now_unix_secs < 0
                {
                    return Err(OnboardingTransitionError::NoSuchStep);
                }
                self.state = JourneyState::Finished {
                    kind,
                    completed_at_unix_secs: Some(now_unix_secs),
                };
                Ok(kind)
            }
        }
    }

    /// Startup's silent completion for a pre-existing setup:
    /// finishes a not-started or in-progress journey as
    /// [`CompletionKind::ExistingSetup`] without ever showing
    /// it. Already finished is left untouched (the original
    /// ending is the truthful one) and reported as `false`.
    /// Returns whether the record changed and must be persisted.
    pub fn silently_complete(&mut self, now_unix_secs: i64) -> bool {
        if self.is_finished() || now_unix_secs < 0 {
            return false;
        }
        self.state = JourneyState::Finished {
            kind: CompletionKind::ExistingSetup,
            completed_at_unix_secs: Some(now_unix_secs),
        };
        true
    }

    /// Deliberate re-run from Settings: resets any state —
    /// including finished — to in progress at
    /// [`OnboardingStep::Welcome`]. This is the *only* way back
    /// from finished, and it is always user-initiated.
    pub fn rerun(&mut self) -> OnboardingStep {
        self.state = JourneyState::InProgress {
            step: OnboardingStep::Welcome,
        };
        OnboardingStep::Welcome
    }
}

/// What startup should do about onboarding. The single place
/// this policy lives; the app renders/persists accordingly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OnboardingDecision {
    /// Show the journey, resuming at this step. The app calls
    /// [`OnboardingRecord::begin`] (idempotent) and persists.
    Show {
        /// Step to display first.
        step: OnboardingStep,
    },
    /// An existing setup proved a prior run: call
    /// [`OnboardingRecord::silently_complete`], persist, and go
    /// straight to Home. Never shown.
    SilentlyComplete,
    /// Nothing to do: already finished, or no database to
    /// persist to (the database error state wins and onboarding
    /// never nags every launch).
    Hide,
    /// The stored settings/record could not be read. Show
    /// nothing, complete nothing, and persist nothing — in
    /// particular never write defaults over the unreadable
    /// blob. The blob stays as-is (quarantine/repair is the
    /// caller's choice) and any readable in-progress record
    /// keeps its resume step for a later, readable launch.
    SuppressUnreadable,
}

/// The startup decision for a stored record (`None` = no record
/// stored yet, e.g. a fresh install or a pre-record build) and
/// the current setup facts.
///
/// Order matters: unreadable stored state suppresses
/// everything (never show, never complete, never overwrite —
/// even when an existing setup would otherwise silently
/// complete); no database hides everything; a finished record
/// hides even if the setup was since wiped (the user already
/// answered); an existing setup silently completes an
/// unfinished journey; otherwise the journey shows, resuming at
/// its stored step.
pub fn decide_onboarding(
    record: Option<&OnboardingRecord>,
    facts: &SetupFacts,
) -> OnboardingDecision {
    if facts.stored_state_unreadable {
        return OnboardingDecision::SuppressUnreadable;
    }
    if !facts.database_available {
        return OnboardingDecision::Hide;
    }
    if let Some(record) = record {
        if record.is_finished() {
            return OnboardingDecision::Hide;
        }
    }
    if facts.has_existing_setup() {
        return OnboardingDecision::SilentlyComplete;
    }
    let step = record
        .and_then(OnboardingRecord::current_step)
        .unwrap_or_default();
    OnboardingDecision::Show { step }
}

// ---------------------------------------------------------------------------
// Sections and actions (empty-state vocabulary)
// ---------------------------------------------------------------------------

/// Top-level app section, mirroring the app's navigation. A core
/// vocabulary type (not the app's UI enum) so empty-state data
/// survives UI refactors; the app maps its sections to and from
/// these.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmptyStateSection {
    /// Home / continue-watching landing.
    #[default]
    Home,
    /// Discover / search across installed extensions.
    Discover,
    /// Movies catalog.
    Movies,
    /// Series catalog.
    Series,
    /// Personal library / watchlist.
    Library,
    /// Extensions / addons.
    Extensions,
    /// Downloads for offline watching.
    Downloads,
    /// Settings. Never empty; included so the mapping from the
    /// app's navigation is total.
    Settings,
}

impl EmptyStateSection {
    /// Every section, in navigation order.
    pub const ALL: [EmptyStateSection; 8] = [
        EmptyStateSection::Home,
        EmptyStateSection::Discover,
        EmptyStateSection::Movies,
        EmptyStateSection::Series,
        EmptyStateSection::Library,
        EmptyStateSection::Extensions,
        EmptyStateSection::Downloads,
        EmptyStateSection::Settings,
    ];
}

/// Something an empty state (or a guidance step) can offer.
/// Actions are intents, not navigation calls: the app executes
/// them, [`Self::target_section`] says where the navigational
/// ones land, and [`Self::label`] is the button copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmptyStateAction {
    /// Go to Extensions with the install field focused — the
    /// first-addon path.
    InstallExtension,
    /// Go to Extensions (manage/check installed sources).
    OpenExtensions,
    /// Go to Discover to find something.
    BrowseDiscover,
    /// Go to Home.
    OpenHome,
    /// Clear the active filter/search narrowing this section.
    ClearFilter,
    /// Clear the selected collection/preset in Library.
    ShowAllLibrary,
    /// Re-run the first-run journey (Settings affordance).
    RerunOnboarding,
}

impl EmptyStateAction {
    /// Button copy, sentence case, verb-first.
    pub fn label(self) -> &'static str {
        match self {
            EmptyStateAction::InstallExtension => "Install an extension",
            EmptyStateAction::OpenExtensions => "Open Extensions",
            EmptyStateAction::BrowseDiscover => "Browse Discover",
            EmptyStateAction::OpenHome => "Go to Home",
            EmptyStateAction::ClearFilter => "Clear filter",
            EmptyStateAction::ShowAllLibrary => "Show all",
            EmptyStateAction::RerunOnboarding => "Run the welcome again",
        }
    }

    /// Section the action lands on, or `None` for in-place
    /// actions (clearing a filter, re-running onboarding) that
    /// stay where they are.
    pub fn target_section(self) -> Option<EmptyStateSection> {
        match self {
            EmptyStateAction::InstallExtension | EmptyStateAction::OpenExtensions => {
                Some(EmptyStateSection::Extensions)
            }
            EmptyStateAction::BrowseDiscover => Some(EmptyStateSection::Discover),
            EmptyStateAction::OpenHome => Some(EmptyStateSection::Home),
            EmptyStateAction::ClearFilter
            | EmptyStateAction::ShowAllLibrary
            | EmptyStateAction::RerunOnboarding => None,
        }
    }
}

// ---------------------------------------------------------------------------
// First-addon guidance
// ---------------------------------------------------------------------------

/// Where the user stands with their first extension. Derived
/// from counts the app already has; guidance is offered only in
/// the first two states, and differently in each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FirstAddonState {
    /// No extension installed: the full install path applies.
    NotInstalled,
    /// An extension is installed but no catalogs have appeared
    /// yet (still loading, or it provides none): the next step
    /// is checking Extensions, not installing another.
    InstalledNoCatalogs,
    /// Extensions and catalogs exist: no guidance needed.
    Ready,
}

impl FirstAddonState {
    /// Derives the state from installed-extension and visible
    /// catalog counts.
    pub fn from_counts(extension_count: u32, catalog_count: u32) -> Self {
        match (extension_count, catalog_count) {
            (0, _) => FirstAddonState::NotInstalled,
            (_, 0) => FirstAddonState::InstalledNoCatalogs,
            _ => FirstAddonState::Ready,
        }
    }
}

/// One step of the first-addon guidance. Copy is data so every
/// surface (welcome flow, Home empty state, Extensions) tells
/// the same story.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GuidanceStep {
    /// Stable id for element ids / analytics-free diagnostics.
    pub id: &'static str,
    /// Short heading, sentence case.
    pub title: &'static str,
    /// One or two plain sentences. Never names, recommends, or
    /// pre-fills a source.
    pub body: &'static str,
    /// The action this step leads to, when it has one.
    pub action: Option<EmptyStateAction>,
}

/// The full first-addon guidance for one [`FirstAddonState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FirstAddonGuidance {
    /// State this guidance is for.
    pub state: FirstAddonState,
    /// Heading for the guidance block.
    pub title: &'static str,
    /// Ordered steps; empty only if a future state needs none.
    pub steps: &'static [GuidanceStep],
    /// The honesty line that accompanies every rendering: no
    /// bundled or recommended source, rights and trust are the
    /// user's call.
    pub caution: &'static str,
}

/// The caution shown with all first-addon guidance.
pub const FIRST_ADDON_CAUTION: &str = "Lighthouse bundles and recommends no sources. Only add \
    extensions you trust, for content you have the right to use.";

const NOT_INSTALLED_STEPS: &[GuidanceStep] = &[
    GuidanceStep {
        id: "first-addon-manifest-link",
        title: "Get an extension's manifest link",
        body: "Extensions are installed from a manifest link you paste in. Lighthouse ships \
               with none and recommends none — the link comes from a source you choose.",
        action: None,
    },
    GuidanceStep {
        id: "first-addon-paste",
        title: "Paste it in Extensions",
        body: "Open Extensions and paste the manifest link into the install field. \
               Nothing installs yet at this point.",
        action: Some(EmptyStateAction::InstallExtension),
    },
    GuidanceStep {
        id: "first-addon-review",
        title: "Review what it can do",
        body: "Before anything installs, Lighthouse shows what the extension declares — \
               its catalogs, metadata, and stream sources — so you can decide with \
               the facts in front of you.",
        action: None,
    },
    GuidanceStep {
        id: "first-addon-catalogs",
        title: "Its catalogs appear on Home",
        body: "After you confirm, the extension's catalogs show up on Home, Discover, \
               Movies, and Series. Removing the extension later removes its catalogs; \
               your library and history stay.",
        action: Some(EmptyStateAction::OpenHome),
    },
];

const NO_CATALOGS_STEPS: &[GuidanceStep] = &[GuidanceStep {
    id: "first-addon-check-extensions",
    title: "Check the extension in Extensions",
    body: "An extension is installed but no catalogs are showing yet. It may still be \
           loading, provide no catalogs, or need attention — Extensions shows its \
           current state.",
    action: Some(EmptyStateAction::OpenExtensions),
}];

/// Guidance for the user's first extension, or `None` once
/// extensions and catalogs exist ([`FirstAddonState::Ready`]) —
/// guidance that outlives its usefulness is nagging.
pub fn first_addon_guidance(state: FirstAddonState) -> Option<FirstAddonGuidance> {
    match state {
        FirstAddonState::NotInstalled => Some(FirstAddonGuidance {
            state,
            title: "Adding your first extension",
            steps: NOT_INSTALLED_STEPS,
            caution: FIRST_ADDON_CAUTION,
        }),
        FirstAddonState::InstalledNoCatalogs => Some(FirstAddonGuidance {
            state,
            title: "No catalogs yet",
            steps: NO_CATALOGS_STEPS,
            caution: FIRST_ADDON_CAUTION,
        }),
        FirstAddonState::Ready => None,
    }
}

// ---------------------------------------------------------------------------
// Empty states per section
// ---------------------------------------------------------------------------

/// Why a section is empty. The cause, not just the section,
/// decides the copy and the action: "no extensions" and "your
/// filter hid everything" must never offer the same button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EmptyStateCause {
    /// No extension installed, so no catalogs can exist.
    NoExtensions,
    /// Extensions exist but this section has nothing yet.
    NoContentYet,
    /// Content exists (or may) but a filter, search, collection,
    /// or preset is narrowing it to nothing.
    FilteredOut,
}

/// Facts about one section at render time, from state the app
/// already holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct EmptyStateContext {
    /// Installed extensions (see [`SetupFacts::extension_count`]).
    pub extension_count: u32,
    /// Items this section would show right now, after any
    /// filter/search. Non-zero means not empty: no empty state.
    pub visible_item_count: u32,
    /// Whether a filter, search query, collection, or preset is
    /// actively narrowing the section.
    pub filter_active: bool,
}

/// A ready-to-render empty state: one primary action, at most
/// one secondary, copy that says why it's empty and what
/// happens next. No invented claims — Downloads in particular
/// must not promise an engine a build may not have; the app
/// layers build-specific honesty over the body if needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EmptyState {
    /// Section this state belongs to.
    pub section: EmptyStateSection,
    /// Why the section is empty.
    pub cause: EmptyStateCause,
    /// Heading, sentence case.
    pub title: &'static str,
    /// One or two plain sentences.
    pub body: &'static str,
    /// The one obvious next step.
    pub primary_action: EmptyStateAction,
    /// Optional quieter alternative.
    pub secondary_action: Option<EmptyStateAction>,
}

/// The empty state for `section` under `context`, or `None`
/// when the section has visible content — and always `None`
/// for Settings, which is never empty.
///
/// Precedence: visible content wins; then an active filter
/// (clearing it is the fix, even with no extensions — the
/// filter is what the user just touched); then no-extensions
/// (install is the fix for catalog sections); then plain
/// no-content-yet.
pub fn empty_state_for(
    section: EmptyStateSection,
    context: &EmptyStateContext,
) -> Option<EmptyState> {
    use EmptyStateAction::*;
    use EmptyStateCause::*;
    use EmptyStateSection::*;

    if section == Settings || context.visible_item_count > 0 {
        return None;
    }

    let no_extensions = context.extension_count == 0;
    let state = |cause, title, body, primary_action, secondary_action| EmptyState {
        section,
        cause,
        title,
        body,
        primary_action,
        secondary_action,
    };

    Some(match section {
        Settings => unreachable!("settings returned above"),
        Extensions if context.filter_active => state(
            FilteredOut,
            "No extensions match",
            "No installed extensions match the current search or filter. Clear it to              see everything installed.",
            ClearFilter,
            None,
        ),
        Extensions if !no_extensions => state(
            NoContentYet,
            "Nothing to show here",
            "Your installed extensions are not listed in this view. Head back Home              to browse their catalogs.",
            OpenHome,
            None,
        ),
        Extensions => state(
            NoExtensions,
            "No extensions installed",
            "Extensions provide catalogs, metadata, and stream sources. Lighthouse bundles \
             none — you choose what to install, and only from sources you trust. What \
             an extension declares is shown before you confirm.",
            InstallExtension,
            Some(OpenHome),
        ),
        Home if context.filter_active => state(
            FilteredOut,
            "Nothing matches",
            "No titles match the current filter. Clear it to see everything again.",
            ClearFilter,
            None,
        ),
        Home if no_extensions => state(
            NoExtensions,
            "Lighthouse is empty — on purpose",
            "Lighthouse ships with no bundled sources. Install an extension and \
             its catalogs will appear here; your library and history stay on this \
             device either way.",
            InstallExtension,
            Some(BrowseDiscover),
        ),
        Home => state(
            NoContentYet,
            "Nothing here yet",
            "Catalogs from your extensions will appear here. If a source was just \
             installed, it may still be loading.",
            OpenExtensions,
            Some(BrowseDiscover),
        ),
        Discover | Movies | Series if context.filter_active => state(
            FilteredOut,
            "Nothing matches",
            "No titles match the current search or filter. Clear it to browse \
             everything your extensions offer.",
            ClearFilter,
            None,
        ),
        Discover | Movies | Series if no_extensions => state(
            NoExtensions,
            "No sources yet",
            "Install an extension and its catalogs will appear here. Lighthouse bundles \
             and recommends none.",
            InstallExtension,
            Some(OpenHome),
        ),
        Discover | Movies | Series => state(
            NoContentYet,
            "Nothing here yet",
            "Your extensions returned no titles for this section yet. Checking the \
             extension's state in Extensions is the next step.",
            OpenExtensions,
            Some(OpenHome),
        ),
        Library if context.filter_active => state(
            FilteredOut,
            "Nothing in this view",
            "No saved titles match the current collection or filter. Show everything \
             to see your whole library.",
            ShowAllLibrary,
            None,
        ),
        Library if no_extensions => state(
            NoExtensions,
            "Your library is empty",
            "Titles you save will live here. Install an extension first so there is \
             something to find and save.",
            InstallExtension,
            Some(BrowseDiscover),
        ),
        Library => state(
            NoContentYet,
            "Your library is empty",
            "Titles you save will live here, ready to pick up any time.",
            BrowseDiscover,
            Some(OpenHome),
        ),
        Downloads if context.filter_active => state(
            FilteredOut,
            "No downloads match",
            "No downloads match the current filter. Clear it to see the whole queue.",
            ClearFilter,
            None,
        ),
        Downloads if no_extensions => state(
            NoExtensions,
            "No downloads",
            "Titles you download for offline watching will queue here. Install an \
             extension first so there is something to download.",
            InstallExtension,
            Some(BrowseDiscover),
        ),
        Downloads => state(
            NoContentYet,
            "No downloads",
            "Titles you download for offline watching will queue here with progress, \
             size, and storage location.",
            BrowseDiscover,
            Some(OpenHome),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(
        database: bool,
        extensions: u32,
        library: u32,
        collections: u32,
        progress: u32,
    ) -> SetupFacts {
        SetupFacts {
            database_available: database,
            stored_state_unreadable: false,
            extension_count: extensions,
            library_item_count: library,
            collection_count: collections,
            smart_collection_count: 0,
            progress_record_count: progress,
            history_record_count: 0,
            download_count: 0,
        }
    }

    #[test]
    fn fresh_install_shows_welcome() {
        let decision = decide_onboarding(None, &facts(true, 0, 0, 0, 0));
        assert_eq!(
            decision,
            OnboardingDecision::Show {
                step: OnboardingStep::Welcome
            }
        );
    }

    #[test]
    fn no_database_suppresses_everything() {
        // Even a fresh install with no record: the seen state
        // could not persist, so never nag every launch.
        assert_eq!(
            decide_onboarding(None, &facts(false, 0, 0, 0, 0)),
            OnboardingDecision::Hide
        );
        let mut record = OnboardingRecord::new();
        record.begin().unwrap();
        assert_eq!(
            decide_onboarding(Some(&record), &facts(false, 0, 0, 0, 0)),
            OnboardingDecision::Hide
        );
    }

    #[test]
    fn any_existing_setup_silently_completes() {
        for f in [
            facts(true, 1, 0, 0, 0),
            facts(true, 0, 1, 0, 0),
            facts(true, 0, 0, 1, 0),
            facts(true, 0, 0, 0, 1),
        ] {
            assert!(f.has_existing_setup());
            assert_eq!(
                decide_onboarding(None, &f),
                OnboardingDecision::SilentlyComplete
            );
            // Also mid-journey: setup appearing (e.g. restored
            // backup) ends the journey without showing it again.
            let mut record = OnboardingRecord::new();
            record.begin().unwrap();
            assert_eq!(
                decide_onboarding(Some(&record), &f),
                OnboardingDecision::SilentlyComplete
            );
        }
    }

    #[test]
    fn finished_never_reshows_even_if_setup_wiped() {
        let mut record = OnboardingRecord::new();
        record.begin().unwrap();
        record.finish(CompletionKind::Skipped, 100).unwrap();
        assert_eq!(
            decide_onboarding(Some(&record), &facts(true, 0, 0, 0, 0)),
            OnboardingDecision::Hide
        );
        // And with a setup present it is Hide, not a redundant
        // silent completion rewriting the original ending.
        assert_eq!(
            decide_onboarding(Some(&record), &facts(true, 2, 0, 0, 0)),
            OnboardingDecision::Hide
        );
    }

    #[test]
    fn in_progress_resumes_at_stored_step() {
        let mut record = OnboardingRecord::new();
        assert_eq!(record.begin().unwrap(), OnboardingStep::Welcome);
        assert_eq!(record.advance().unwrap(), OnboardingStep::AddSource);
        assert_eq!(
            decide_onboarding(Some(&record), &facts(true, 0, 0, 0, 0)),
            OnboardingDecision::Show {
                step: OnboardingStep::AddSource
            }
        );
        // begin() on relaunch is idempotent, not a restart.
        assert_eq!(record.begin().unwrap(), OnboardingStep::AddSource);
    }

    #[test]
    fn journey_transitions_are_checked() {
        let mut record = OnboardingRecord::new();
        assert_eq!(record.advance(), Err(OnboardingTransitionError::NotStarted));
        assert_eq!(record.back(), Err(OnboardingTransitionError::NotStarted));
        assert_eq!(
            record.finish(CompletionKind::Explore, 1),
            Err(OnboardingTransitionError::NotStarted)
        );

        record.begin().unwrap();
        assert_eq!(record.back(), Err(OnboardingTransitionError::NoSuchStep));
        // Non-user endings are not finishable by hand.
        assert_eq!(
            record.finish(CompletionKind::ExistingSetup, 1),
            Err(OnboardingTransitionError::NoSuchStep)
        );
        assert_eq!(
            record.finish(CompletionKind::LegacySeen, 1),
            Err(OnboardingTransitionError::NoSuchStep)
        );
        assert_eq!(
            record.finish(CompletionKind::Explore, -1),
            Err(OnboardingTransitionError::NoSuchStep)
        );
        assert!(!record.is_finished(), "failed transitions change nothing");

        record.advance().unwrap();
        assert!(OnboardingStep::AddSource.is_last());
        assert_eq!(record.advance(), Err(OnboardingTransitionError::NoSuchStep));
        assert_eq!(record.back().unwrap(), OnboardingStep::Welcome);
        record.advance().unwrap();
        assert_eq!(
            record
                .finish(CompletionKind::ConfigureExtension, 42)
                .unwrap(),
            CompletionKind::ConfigureExtension
        );
        assert_eq!(
            record.state,
            JourneyState::Finished {
                kind: CompletionKind::ConfigureExtension,
                completed_at_unix_secs: Some(42),
            }
        );
        assert_eq!(
            record.begin(),
            Err(OnboardingTransitionError::AlreadyFinished)
        );
        assert_eq!(
            record.advance(),
            Err(OnboardingTransitionError::AlreadyFinished)
        );
        assert_eq!(
            record.finish(CompletionKind::Skipped, 43),
            Err(OnboardingTransitionError::AlreadyFinished)
        );
    }

    #[test]
    fn skip_is_available_from_every_step() {
        for advance_first in [false, true] {
            let mut record = OnboardingRecord::new();
            record.begin().unwrap();
            if advance_first {
                record.advance().unwrap();
            }
            record.finish(CompletionKind::Skipped, 7).unwrap();
            assert!(record.is_finished());
        }
    }

    #[test]
    fn silently_complete_is_once_and_preserves_original_ending() {
        let mut record = OnboardingRecord::new();
        assert!(record.silently_complete(10));
        assert_eq!(
            record.state,
            JourneyState::Finished {
                kind: CompletionKind::ExistingSetup,
                completed_at_unix_secs: Some(10),
            }
        );
        assert!(!record.silently_complete(11));

        let mut explored = OnboardingRecord::new();
        explored.begin().unwrap();
        explored.finish(CompletionKind::Explore, 5).unwrap();
        assert!(!explored.silently_complete(99));
        assert_eq!(
            explored.state,
            JourneyState::Finished {
                kind: CompletionKind::Explore,
                completed_at_unix_secs: Some(5),
            }
        );
    }

    #[test]
    fn rerun_is_the_only_way_back_from_finished() {
        let mut record = OnboardingRecord::from_legacy_seen(true);
        assert!(record.is_finished());
        assert_eq!(record.rerun(), OnboardingStep::Welcome);
        assert_eq!(record.current_step(), Some(OnboardingStep::Welcome));
        record.finish(CompletionKind::Explore, 3).unwrap();
        assert!(record.is_finished());
    }

    #[test]
    fn legacy_seen_migration() {
        let seen = OnboardingRecord::from_legacy_seen(true);
        assert_eq!(
            seen.state,
            JourneyState::Finished {
                kind: CompletionKind::LegacySeen,
                completed_at_unix_secs: None,
            }
        );
        assert_eq!(
            decide_onboarding(Some(&seen), &facts(true, 0, 0, 0, 0)),
            OnboardingDecision::Hide
        );

        let unseen = OnboardingRecord::from_legacy_seen(false);
        assert_eq!(unseen.state, JourneyState::NotStarted);
        assert_eq!(
            decide_onboarding(Some(&unseen), &facts(true, 0, 0, 0, 0)),
            OnboardingDecision::Show {
                step: OnboardingStep::Welcome
            }
        );
        // Pre-flag install with a setup: silent completion.
        assert_eq!(
            decide_onboarding(Some(&unseen), &facts(true, 1, 0, 0, 0)),
            OnboardingDecision::SilentlyComplete
        );
    }

    #[test]
    fn serde_round_trip_and_version_gate() {
        let mut record = OnboardingRecord::new();
        record.begin().unwrap();
        record.advance().unwrap();
        let json = serde_json::to_string(&record).unwrap();
        let back: OnboardingRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back, record);
        assert_eq!(back.version(), ONBOARDING_VERSION);

        let future = json.replace(
            &format!("\"version\":{ONBOARDING_VERSION}"),
            &format!("\"version\":{}", ONBOARDING_VERSION + 1),
        );
        assert!(serde_json::from_str::<OnboardingRecord>(&future).is_err());
        let zero = json.replace(
            &format!("\"version\":{ONBOARDING_VERSION}"),
            "\"version\":0",
        );
        assert!(serde_json::from_str::<OnboardingRecord>(&zero).is_err());
        // A partial blob is incomplete stored state: rejected,
        // never defaulted to not-started (see
        // `incomplete_record_blob_is_rejected_not_defaulted`).
        assert!(serde_json::from_str::<OnboardingRecord>("{}").is_err());
    }

    #[test]
    fn serde_rejects_inconsistent_finished_states() {
        // Finished without a timestamp (non-legacy).
        let no_time = r#"{"version":1,"state":{"state":"finished","kind":"explore"}}"#;
        assert!(serde_json::from_str::<OnboardingRecord>(no_time).is_err());
        // Legacy with an invented timestamp.
        let legacy_time = r#"{"version":1,"state":{"state":"finished","kind":"legacy_seen","completed_at_unix_secs":5}}"#;
        assert!(serde_json::from_str::<OnboardingRecord>(legacy_time).is_err());
        // Negative timestamp.
        let negative = r#"{"version":1,"state":{"state":"finished","kind":"skipped","completed_at_unix_secs":-1}}"#;
        assert!(serde_json::from_str::<OnboardingRecord>(negative).is_err());
        // The honest legacy shape loads.
        let legacy = r#"{"version":1,"state":{"state":"finished","kind":"legacy_seen"}}"#;
        let record: OnboardingRecord = serde_json::from_str(legacy).unwrap();
        assert!(record.is_finished());
    }

    #[test]
    fn first_addon_state_derivation() {
        assert_eq!(
            FirstAddonState::from_counts(0, 0),
            FirstAddonState::NotInstalled
        );
        assert_eq!(
            FirstAddonState::from_counts(0, 3),
            FirstAddonState::NotInstalled
        );
        assert_eq!(
            FirstAddonState::from_counts(1, 0),
            FirstAddonState::InstalledNoCatalogs
        );
        assert_eq!(FirstAddonState::from_counts(1, 1), FirstAddonState::Ready);
    }

    #[test]
    fn first_addon_guidance_covers_install_path_without_recommending() {
        let guidance = first_addon_guidance(FirstAddonState::NotInstalled).unwrap();
        let ids: Vec<_> = guidance.steps.iter().map(|s| s.id).collect();
        assert_eq!(
            ids,
            [
                "first-addon-manifest-link",
                "first-addon-paste",
                "first-addon-review",
                "first-addon-catalogs",
            ]
        );
        // The install action is offered exactly where the user
        // acts; review precedes any confirmation.
        assert_eq!(
            guidance.steps[1].action,
            Some(EmptyStateAction::InstallExtension)
        );
        for step in guidance.steps {
            assert!(!step.title.is_empty() && !step.body.is_empty());
            let lower = step.body.to_lowercase();
            assert!(
                !lower.contains("recommended source") && !lower.contains("we recommend"),
                "guidance must never recommend a source: {}",
                step.body
            );
        }
        assert!(guidance.caution.contains("recommends no sources"));

        let waiting = first_addon_guidance(FirstAddonState::InstalledNoCatalogs).unwrap();
        assert_eq!(waiting.steps.len(), 1);
        assert_eq!(
            waiting.steps[0].action,
            Some(EmptyStateAction::OpenExtensions)
        );

        assert!(first_addon_guidance(FirstAddonState::Ready).is_none());
    }

    #[test]
    fn user_visible_copy_says_lighthouse_and_settings_key_is_unchanged() {
        // Display rename only: copy says Lighthouse, but the
        // persisted settings key must not move or saved onboarding
        // state would be orphaned.
        assert_eq!(ONBOARDING_SETTINGS_KEY, "onboarding");
        let guidance = first_addon_guidance(FirstAddonState::NotInstalled).unwrap();
        assert!(guidance.caution.starts_with("Lighthouse bundles"));
        for step in guidance.steps {
            assert!(
                !step.body.contains("Cinema") && !step.body.contains("Chez Haruo"),
                "old display name in guidance copy: {}",
                step.body
            );
        }
        for section in EmptyStateSection::ALL {
            if let Some(state) = empty_state_for(section, &context(0, 0, false)) {
                assert!(
                    !state.title.contains("inema") && !state.body.contains("inema"),
                    "old display name in {section:?} empty state: {} / {}",
                    state.title,
                    state.body
                );
            }
        }
        let home = empty_state_for(EmptyStateSection::Home, &context(0, 0, false)).unwrap();
        assert!(home
            .body
            .starts_with("Lighthouse ships with no bundled sources."));
    }

    fn context(extensions: u32, visible: u32, filter: bool) -> EmptyStateContext {
        EmptyStateContext {
            extension_count: extensions,
            visible_item_count: visible,
            filter_active: filter,
        }
    }

    #[test]
    fn content_and_settings_have_no_empty_state() {
        for section in EmptyStateSection::ALL {
            assert!(empty_state_for(section, &context(0, 1, false)).is_none());
            assert!(empty_state_for(section, &context(2, 5, true)).is_none());
        }
        assert!(empty_state_for(EmptyStateSection::Settings, &context(0, 0, false)).is_none());
        assert!(empty_state_for(EmptyStateSection::Settings, &context(0, 0, true)).is_none());
    }

    #[test]
    fn no_extensions_offers_install_in_catalog_sections() {
        for section in [
            EmptyStateSection::Home,
            EmptyStateSection::Discover,
            EmptyStateSection::Movies,
            EmptyStateSection::Series,
            EmptyStateSection::Library,
            EmptyStateSection::Extensions,
            EmptyStateSection::Downloads,
        ] {
            let state = empty_state_for(section, &context(0, 0, false)).unwrap();
            assert_eq!(state.section, section);
            assert_eq!(state.cause, EmptyStateCause::NoExtensions);
            assert_eq!(state.primary_action, EmptyStateAction::InstallExtension);
            assert_eq!(
                state.primary_action.target_section(),
                Some(EmptyStateSection::Extensions)
            );
        }
    }

    #[test]
    fn filter_empty_offers_clearing_not_installing() {
        // Even with no extensions, the filter the user just
        // touched is the thing to undo first.
        for section in [
            EmptyStateSection::Home,
            EmptyStateSection::Discover,
            EmptyStateSection::Movies,
            EmptyStateSection::Series,
        ] {
            let state = empty_state_for(section, &context(0, 0, true)).unwrap();
            assert_eq!(state.cause, EmptyStateCause::FilteredOut);
            assert_eq!(state.primary_action, EmptyStateAction::ClearFilter);
            assert_eq!(state.primary_action.target_section(), None);
        }
        let library = empty_state_for(EmptyStateSection::Library, &context(1, 0, true)).unwrap();
        assert_eq!(library.cause, EmptyStateCause::FilteredOut);
        assert_eq!(library.primary_action, EmptyStateAction::ShowAllLibrary);
    }

    #[test]
    fn extensions_without_content_point_at_extensions_or_discover() {
        for section in [
            EmptyStateSection::Home,
            EmptyStateSection::Discover,
            EmptyStateSection::Movies,
            EmptyStateSection::Series,
        ] {
            let state = empty_state_for(section, &context(1, 0, false)).unwrap();
            assert_eq!(state.cause, EmptyStateCause::NoContentYet);
            assert_eq!(state.primary_action, EmptyStateAction::OpenExtensions);
        }
        for section in [EmptyStateSection::Library, EmptyStateSection::Downloads] {
            let state = empty_state_for(section, &context(1, 0, false)).unwrap();
            assert_eq!(state.cause, EmptyStateCause::NoContentYet);
            assert_eq!(state.primary_action, EmptyStateAction::BrowseDiscover);
            assert_eq!(
                state.primary_action.target_section(),
                Some(EmptyStateSection::Discover)
            );
        }
    }

    #[test]
    fn every_empty_state_has_copy_and_distinct_actions() {
        for section in EmptyStateSection::ALL {
            for ctx in [
                context(0, 0, false),
                context(0, 0, true),
                context(1, 0, false),
                context(1, 0, true),
            ] {
                if let Some(state) = empty_state_for(section, &ctx) {
                    assert!(!state.title.is_empty(), "{section:?} title");
                    assert!(!state.body.is_empty(), "{section:?} body");
                    assert!(!state.primary_action.label().is_empty());
                    if let Some(secondary) = state.secondary_action {
                        assert_ne!(secondary, state.primary_action, "{section:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn unreadable_stored_state_never_marks_complete_or_shows() {
        // OC-2: a corrupt settings/record blob must not fail open
        // to "new user" (Show) or be silently completed and
        // overwritten with defaults, even with an existing setup.
        for setup in [facts(true, 0, 0, 0, 0), facts(true, 1, 0, 0, 0)] {
            let mut f = setup;
            f.stored_state_unreadable = true;
            assert_eq!(
                decide_onboarding(None, &f),
                OnboardingDecision::SuppressUnreadable
            );
            let unseen = OnboardingRecord::from_legacy_seen(false);
            assert_eq!(
                decide_onboarding(Some(&unseen), &f),
                OnboardingDecision::SuppressUnreadable
            );
        }
    }

    #[test]
    fn unreadable_stored_state_preserves_resume_step() {
        // Mid-journey at AddSource, then a launch where the
        // stored state cannot be read: suppress without touching
        // the record, and resume at the stored step once the
        // state reads cleanly again.
        let mut record = OnboardingRecord::new();
        record.begin().unwrap();
        record.advance().unwrap();

        let mut corrupt = facts(true, 0, 0, 0, 0);
        corrupt.stored_state_unreadable = true;
        assert_eq!(
            decide_onboarding(Some(&record), &corrupt),
            OnboardingDecision::SuppressUnreadable
        );
        assert_eq!(record.current_step(), Some(OnboardingStep::AddSource));
        assert!(!record.is_finished());

        assert_eq!(
            decide_onboarding(Some(&record), &facts(true, 0, 0, 0, 0)),
            OnboardingDecision::Show {
                step: OnboardingStep::AddSource
            }
        );
    }

    #[test]
    fn smart_history_and_download_only_setups_silently_complete() {
        // OC-2: a returning user whose only remaining state is
        // smart collections (or history/downloads) is an existing
        // setup, never a welcome screen.
        for mutate in [
            |f: &mut SetupFacts| f.smart_collection_count = 1,
            |f: &mut SetupFacts| f.history_record_count = 1,
            |f: &mut SetupFacts| f.download_count = 1,
        ] {
            let mut f = facts(true, 0, 0, 0, 0);
            mutate(&mut f);
            assert!(f.has_existing_setup());
            assert_eq!(
                decide_onboarding(None, &f),
                OnboardingDecision::SilentlyComplete
            );
        }
    }

    #[test]
    fn incomplete_record_blob_is_rejected_not_defaulted() {
        // A partial blob is corrupt stored state, not a fresh
        // not-started record: defaulting it would let startup
        // silently complete and overwrite whatever was there.
        for blob in [
            "{}",
            r#"{"version":1}"#,
            r#"{"state":{"state":"not_started"}}"#,
            r#"{"version":1,"state":{"state":"in_progress"}}"#,
            r#"{"version":1,"state":{"state":"finished"}}"#,
        ] {
            assert!(
                serde_json::from_str::<OnboardingRecord>(blob).is_err(),
                "incomplete blob must not load: {blob}"
            );
        }
    }

    #[test]
    fn action_labels_and_targets() {
        assert_eq!(
            EmptyStateAction::InstallExtension.label(),
            "Install an extension"
        );
        assert_eq!(
            EmptyStateAction::RerunOnboarding.target_section(),
            None,
            "re-run stays in place (Settings)"
        );
        assert_eq!(
            EmptyStateAction::OpenHome.target_section(),
            Some(EmptyStateSection::Home)
        );
    }
}
