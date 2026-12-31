//! Library collections domain model (BACKLOG #8): CRUD invariants,
//! smart-collection rule composition, and the versioned
//! import/export format. Pure types + decisions, no I/O.
//!
//! # What already exists, and what this module adds
//!
//! - [`crate::Collection`] (profile.rs) is the manual collection:
//!   id, owning profile, name, description, ordered `item_ids`,
//!   with `add_item`/`remove_item` deduping. Its `validate` only
//!   checks a non-empty name and valid member ids.
//! - [`crate::smart`] owns smart rule types, per-rule validation,
//!   and evaluation. Nothing here re-validates rule bounds or
//!   re-implements matching; this module composes rule sets and
//!   checks properties of the *set* (duplicates, contradictions)
//!   that a single rule cannot see.
//! - `lighthouse-db` persists manual and smart collections in separate
//!   tables, each `UNIQUE (profile_id, name)`. That constraint is
//!   byte-exact and per-table, so `"Watchlist"` (manual) and
//!   `" watchlist "` (smart) coexist in the DB while colliding in
//!   every UI list. The invariants below are the stricter,
//!   canonical rules the app layer must enforce on create/rename/
//!   import until the DB constraint catches up:
//!
//!   1. **Names are stored canonical**: trimmed, internal
//!      whitespace collapsed to single spaces, no control or
//!      bidi embedding/override/isolate characters (legitimate
//!      ZWNJ/ZWJ and bidi marks are kept),
//!      1..=[`MAX_COLLECTION_NAME_CHARS`] chars
//!      ([`normalize_collection_name`]).
//!   2. **Uniqueness is per profile across both kinds**,
//!      case-insensitively on the canonical name
//!      ([`collection_name_key`], [`ensure_name_available`]).
//!   3. **Descriptions are canonical or absent**: trimmed, empty
//!      becomes `None`, at most
//!      [`MAX_COLLECTION_DESCRIPTION_CHARS`] chars
//!      ([`normalize_collection_description`]).
//!   4. **Manual membership is an ordered set**: no duplicate
//!      item ids, at most [`MAX_COLLECTION_ITEMS`] items, every
//!      id valid ([`Collection::validate_invariants`]). Order is
//!      display order; [`Collection::insert_item`] and
//!      [`Collection::move_item`] are the reorder operations the
//!      DB's `position` column persists.
//!   5. **Smart rule sets are duplicate-free and, under
//!      [`MatchMode::All`], non-contradictory**
//!      ([`validate_smart_rules_strict`]). A contradictory `All`
//!      set matches nothing forever — that is a builder bug to
//!      surface at save time, not an empty collection to explain
//!      at read time.
//!
//! Existing rows written before these rules may be non-canonical;
//! they are not corrupt. Normalize on next edit (rename /
//! description change / import) rather than failing reads:
//! `validate_invariants` is a write-path gate, not a read-path one.
//!
//! # Import/export
//!
//! [`CollectionsExport`] is the portable document: a format tag, a
//! version, and [`CollectionDef`]s for both kinds. It carries no
//! collection ids and no profile id — import mints fresh ids under
//! the target profile, so an export can move between profiles and
//! installs without identity collisions. Fail closed like
//! [`crate::smart`]: unknown format tag, unknown version, unknown
//! fields, or any invalid definition rejects the whole document,
//! never a partial import. [`plan_import`] then resolves name
//! conflicts against the target profile deterministically
//! (skip / rename / fail) before anything is written.
//!
//! This crate has no JSON dependency outside dev-dependencies;
//! callers serialize/deserialize with serde and must call
//! [`CollectionsExport::validate`] (or [`plan_import`], which
//! validates) after deserializing, since serde bypasses
//! constructors — the usual convention in this crate.

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::media::MediaId;
use crate::profile::Collection;
use crate::smart::{MatchMode, SmartCollectionRules, SmartRule, SMART_RULES_MAX};
use crate::{ValidationError, ValidationResult};

/// Maximum canonical collection-name length, in chars.
pub const MAX_COLLECTION_NAME_CHARS: usize = 80;
/// Maximum canonical description length, in chars.
pub const MAX_COLLECTION_DESCRIPTION_CHARS: usize = 500;
/// Maximum items in one manual collection. Bounds the DB
/// `position` rewrite on reorder and import work; a personal
/// library list past this is a catalog, not a collection.
pub const MAX_COLLECTION_ITEMS: usize = 10_000;
/// Maximum collections in one export document (and therefore in
/// one import). Bounds untrusted-input work.
pub const MAX_EXPORT_COLLECTIONS: usize = 500;
/// Maximum total manual items across one export document.
pub const MAX_EXPORT_ITEMS: usize = 50_000;
/// Format tag identifying a collections export document.
pub const COLLECTIONS_EXPORT_FORMAT: &str = "lighthouse/collections";
/// The only export version this build reads or writes.
pub const COLLECTIONS_EXPORT_VERSION: u32 = 1;

/// Errors from collection CRUD, rule composition, and import
/// planning. Plain field validation reuses [`ValidationError`].
#[derive(Debug, Error, PartialEq)]
pub enum CollectionError {
    /// A field failed validation (empty/overlong name, bad id, …).
    #[error(transparent)]
    Validation(#[from] ValidationError),
    /// Another collection in the profile already uses this name
    /// (case-insensitively, across manual and smart kinds).
    #[error("a collection named {name:?} already exists in this profile")]
    NameTaken {
        /// The canonical name that collided.
        name: String,
    },
    /// An insert/move index was past the end of the item list.
    #[error("index {index} is out of range for {len} items")]
    IndexOutOfRange {
        /// The rejected index.
        index: usize,
        /// Item count at the time of the call.
        len: usize,
    },
    /// The collection already holds [`MAX_COLLECTION_ITEMS`].
    #[error("collection already holds the maximum of {MAX_COLLECTION_ITEMS} items")]
    TooManyItems,
    /// Rule sets with different [`MatchMode`]s cannot be flattened
    /// into one flat set (smart.rs has no nested groups by design).
    #[error("cannot compose rule sets with different match modes into one flat set")]
    MixedMatchModes,
    /// A smart rule set can never match (or repeats a rule).
    #[error("invalid smart rule set: {0}")]
    ContradictoryRules(String),
    /// The export document is not a collections export, or is a
    /// version this build does not understand. Fail closed: never
    /// partially import a future format.
    #[error("unsupported collections export: {0}")]
    UnsupportedExport(String),
}

/// Convenience alias for collection results.
pub type CollectionResult<T> = Result<T, CollectionError>;

fn reject_control_chars(field: &'static str, value: &str) -> ValidationResult<()> {
    // Whitespace controls (\t, \n, \r) are fine: names collapse
    // them, descriptions keep them. Other controls are not text.
    let bad = value.chars().any(|c| c.is_control() && !c.is_whitespace());
    if bad {
        return Err(ValidationError::OutOfRange {
            field,
            value: "contains control characters".to_owned(),
        });
    }
    Ok(())
}

fn reject_bidi_spoofing(field: &'static str, value: &str) -> ValidationResult<()> {
    // Display-spoofing formatting (B-3, narrowed by I-10): bidi
    // embeddings/overrides (U+202A..=U+202E) and isolates
    // (U+2066..=U+2069) can reorder how a name renders versus
    // what it contains, and the purely invisible ZWSP/BOM make
    // distinct names look identical. Those stay rejected here —
    // this is the single gate create/rename/import funnel
    // through, so it must reject rather than the DB write paths.
    // ZWNJ/ZWJ (U+200C/U+200D) are meaning-bearing in
    // Persian/Arabic-script spelling, the bidi marks ALM/LRM/RLM
    // (U+061C/U+200E/U+200F) are how users fix punctuation
    // placement in mixed-direction names, and the word joiner
    // (U+2060) is ordinary typography: all pass verbatim.
    let bad = value.chars().any(|c| {
        matches!(
            c,
            '\u{200b}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}'
        )
    });
    if bad {
        return Err(ValidationError::OutOfRange {
            field,
            value: "contains bidirectional override/isolate or zero-width characters".to_owned(),
        });
    }
    Ok(())
}

/// Invisible-but-legitimate format characters (see
/// [`reject_bidi_spoofing`]): fine inside a name, but a name
/// consisting only of them renders empty.
fn is_invisible_format(c: char) -> bool {
    matches!(c, '\u{061c}' | '\u{200c}'..='\u{200f}' | '\u{2060}')
}

/// Canonicalizes a collection name: trims, collapses every
/// internal whitespace run to one space, and enforces
/// 1..=[`MAX_COLLECTION_NAME_CHARS`] chars with no control or
/// bidi embedding/override/isolate characters. Legitimate
/// ZWNJ/ZWJ and bidi marks are preserved (I-10); a name made
/// only of invisible format characters counts as empty. The
/// result is the only form that should be stored.
pub fn normalize_collection_name(name: &str) -> ValidationResult<String> {
    reject_control_chars("collection name", name)?;
    reject_bidi_spoofing("collection name", name)?;
    let canonical = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if canonical
        .chars()
        .filter(|c| *c != ' ')
        .all(is_invisible_format)
    {
        return Err(ValidationError::EmptyField {
            field: "collection name",
        });
    }
    if canonical.chars().count() > MAX_COLLECTION_NAME_CHARS {
        return Err(ValidationError::OutOfRange {
            field: "collection name",
            value: format!(
                "{} chars (max {MAX_COLLECTION_NAME_CHARS})",
                canonical.chars().count()
            ),
        });
    }
    Ok(canonical)
}

/// The uniqueness key for a name: canonical form, lowercased.
/// Two collections in one profile conflict iff their keys are
/// equal — regardless of kind. An un-normalizable name keys as
/// its trimmed lowercase form, so conflict checks against legacy
/// rows still behave sensibly.
pub fn collection_name_key(name: &str) -> String {
    match normalize_collection_name(name) {
        Ok(canonical) => canonical.to_lowercase(),
        Err(_) => name.trim().to_lowercase(),
    }
}

/// Canonicalizes a description: trims, maps empty/whitespace-only
/// to `None`, enforces [`MAX_COLLECTION_DESCRIPTION_CHARS`].
/// Internal newlines/tabs are kept (multi-line descriptions are
/// legitimate); other control characters are rejected.
pub fn normalize_collection_description(
    description: Option<&str>,
) -> ValidationResult<Option<String>> {
    let Some(description) = description else {
        return Ok(None);
    };
    reject_control_chars("collection description", description)?;
    let trimmed = description.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_COLLECTION_DESCRIPTION_CHARS {
        return Err(ValidationError::OutOfRange {
            field: "collection description",
            value: format!(
                "{} chars (max {MAX_COLLECTION_DESCRIPTION_CHARS})",
                trimmed.chars().count()
            ),
        });
    }
    Ok(Some(trimmed.to_owned()))
}

/// Checks `candidate` against the names already in a profile —
/// manual **and** smart names together — and returns the
/// canonical name to store. `excluding` is the current name of
/// the collection being renamed, so keeping (or merely
/// re-casing) its own name is not a conflict.
pub fn ensure_name_available<'a>(
    existing_names: impl IntoIterator<Item = &'a str>,
    candidate: &str,
    excluding: Option<&str>,
) -> CollectionResult<String> {
    let canonical = normalize_collection_name(candidate)?;
    let key = canonical.to_lowercase();
    let excluded_key = excluding.map(collection_name_key);
    for existing in existing_names {
        let existing_key = collection_name_key(existing);
        if existing_key == key && Some(&existing_key) != excluded_key.as_ref() {
            return Err(CollectionError::NameTaken { name: canonical });
        }
    }
    Ok(canonical)
}

impl Collection {
    /// Strict write-path validation: everything
    /// [`Collection::validate`] checks, plus canonical name and
    /// description, no duplicate items, and the item bound.
    /// See the module docs for why reads must not gate on this.
    pub fn validate_invariants(&self) -> CollectionResult<()> {
        if normalize_collection_name(&self.name)? != self.name {
            return Err(ValidationError::OutOfRange {
                field: "collection name",
                value: format!("{:?} is not in canonical form", self.name),
            }
            .into());
        }
        if normalize_collection_description(self.description.as_deref())? != self.description {
            return Err(ValidationError::OutOfRange {
                field: "collection description",
                value: "not in canonical form".to_owned(),
            }
            .into());
        }
        if self.item_ids.len() > MAX_COLLECTION_ITEMS {
            return Err(CollectionError::TooManyItems);
        }
        for (index, id) in self.item_ids.iter().enumerate() {
            id.validate()?;
            if self.item_ids[..index].contains(id) {
                return Err(ValidationError::OutOfRange {
                    field: "collection items",
                    value: format!("duplicate item: {id}"),
                }
                .into());
            }
        }
        Ok(())
    }

    /// Renames to the canonical form of `new_name`, rejecting a
    /// case-insensitive collision with any other collection in
    /// the profile (`existing_names` = manual + smart names,
    /// including this collection's current name).
    pub fn rename<'a>(
        &mut self,
        new_name: &str,
        existing_names: impl IntoIterator<Item = &'a str>,
    ) -> CollectionResult<()> {
        let canonical = ensure_name_available(existing_names, new_name, Some(self.name.as_str()))?;
        self.name = canonical;
        Ok(())
    }

    /// Sets the description to its canonical form (`None` clears).
    pub fn set_description(&mut self, description: Option<&str>) -> CollectionResult<()> {
        self.description = normalize_collection_description(description)?;
        Ok(())
    }

    /// Whether `id` is a member.
    pub fn contains_item(&self, id: &MediaId) -> bool {
        self.item_ids.contains(id)
    }

    /// Inserts `id` at `index` (0..=len; `len` appends, like
    /// [`Collection::add_item`]). Returns `false` without changing
    /// anything if already a member — membership is a set, order
    /// changes go through [`Collection::move_item`].
    pub fn insert_item(&mut self, index: usize, id: MediaId) -> CollectionResult<bool> {
        id.validate()?;
        if index > self.item_ids.len() {
            return Err(CollectionError::IndexOutOfRange {
                index,
                len: self.item_ids.len(),
            });
        }
        if self.contains_item(&id) {
            return Ok(false);
        }
        if self.item_ids.len() >= MAX_COLLECTION_ITEMS {
            return Err(CollectionError::TooManyItems);
        }
        self.item_ids.insert(index, id);
        Ok(true)
    }

    /// Moves the item at `from` so it ends up at index `to`
    /// (both 0..len). Moving to its own index is a no-op
    /// returning `false`; a real move returns `true`.
    pub fn move_item(&mut self, from: usize, to: usize) -> CollectionResult<bool> {
        let len = self.item_ids.len();
        for index in [from, to] {
            if index >= len {
                return Err(CollectionError::IndexOutOfRange { index, len });
            }
        }
        if from == to {
            return Ok(false);
        }
        let id = self.item_ids.remove(from);
        self.item_ids.insert(to, id);
        Ok(true)
    }

    /// Moves member `id` to index `to`. `Ok(false)` if `id` is
    /// not a member or already at `to`.
    pub fn move_item_to(&mut self, id: &MediaId, to: usize) -> CollectionResult<bool> {
        match self.item_ids.iter().position(|existing| existing == id) {
            Some(from) => self.move_item(from, to),
            None => Ok(false),
        }
    }
}

/// Two rules are duplicates if they claim the same thing; genre
/// labels compare case-insensitively after trimming, matching
/// evaluation semantics in [`crate::smart`].
fn rules_duplicate(a: &SmartRule, b: &SmartRule) -> bool {
    match (a, b) {
        (
            SmartRule::Genre {
                genre: ga,
                negated: na,
            },
            SmartRule::Genre {
                genre: gb,
                negated: nb,
            },
        ) => na == nb && ga.trim().eq_ignore_ascii_case(gb.trim()),
        _ => a == b,
    }
}

/// Strict smart-rule-set validation: [`SmartCollectionRules::validate`]
/// (version, count, per-rule bounds — owned by smart.rs), plus
/// set-level properties:
///
/// - no duplicate rules, in either match mode (a repeat is a
///   builder bug; under `Any` it is also dead weight);
/// - under [`MatchMode::All`], no contradictions: a boolean fact
///   claimed both ways, `Genre is X` with `Genre is not X`,
///   kind sets with empty intersection, or year/rating ranges
///   with empty intersection. Such a set matches nothing, ever.
///
/// Under [`MatchMode::Any`] contradictions are fine (each side
/// matches something) and are not rejected.
pub fn validate_smart_rules_strict(rules: &SmartCollectionRules) -> CollectionResult<()> {
    rules.validate()?;
    for (index, rule) in rules.rules.iter().enumerate() {
        if rules.rules[..index]
            .iter()
            .any(|earlier| rules_duplicate(earlier, rule))
        {
            return Err(CollectionError::ContradictoryRules(format!(
                "duplicate rule: {rule:?}"
            )));
        }
    }
    if rules.match_mode == MatchMode::Any {
        return Ok(());
    }
    // All: intersect the claims.
    let mut finished: Option<bool> = None;
    let mut unfinished: Option<bool> = None;
    let mut favorite: Option<bool> = None;
    let mut genres_for: Vec<String> = Vec::new();
    let mut genres_against: Vec<String> = Vec::new();
    let mut kinds: Option<Vec<crate::media::MediaKind>> = None;
    let mut year: (Option<u16>, Option<u16>) = (None, None);
    let mut rating: (Option<f32>, Option<f32>) = (None, None);

    fn claim(slot: &mut Option<bool>, value: bool, fact: &str) -> CollectionResult<()> {
        match slot {
            Some(existing) if *existing != value => Err(CollectionError::ContradictoryRules(
                format!("{fact} claimed both true and false"),
            )),
            _ => {
                *slot = Some(value);
                Ok(())
            }
        }
    }

    for rule in &rules.rules {
        match rule {
            SmartRule::Genre { genre, negated } => {
                let label = genre.trim().to_lowercase();
                if *negated {
                    genres_against.push(label);
                } else {
                    genres_for.push(label);
                }
            }
            SmartRule::Kind { kinds: accepted } => match &mut kinds {
                None => kinds = Some(accepted.clone()),
                Some(current) => current.retain(|kind| accepted.contains(kind)),
            },
            SmartRule::Year { min, max } => {
                if let Some(min) = min {
                    year.0 = Some(year.0.map_or(*min, |cur| cur.max(*min)));
                }
                if let Some(max) = max {
                    year.1 = Some(year.1.map_or(*max, |cur| cur.min(*max)));
                }
            }
            SmartRule::Rating { min, max } => {
                if let Some(min) = min {
                    rating.0 = Some(rating.0.map_or(*min, |cur| cur.max(*min)));
                }
                if let Some(max) = max {
                    rating.1 = Some(rating.1.map_or(*max, |cur| cur.min(*max)));
                }
            }
            SmartRule::Finished { value } => claim(&mut finished, *value, "finished")?,
            SmartRule::Unfinished { value } => claim(&mut unfinished, *value, "unfinished")?,
            SmartRule::Favorite { value } => claim(&mut favorite, *value, "favorite")?,
        }
    }
    if let Some(label) = genres_for
        .iter()
        .find(|label| genres_against.contains(label))
    {
        return Err(CollectionError::ContradictoryRules(format!(
            "genre {label:?} claimed both present and absent"
        )));
    }
    if kinds.is_some_and(|kinds| kinds.is_empty()) {
        return Err(CollectionError::ContradictoryRules(
            "kind rules have empty intersection".to_owned(),
        ));
    }
    if let (Some(min), Some(max)) = year {
        if min > max {
            return Err(CollectionError::ContradictoryRules(format!(
                "year ranges intersect to {min}..={max}"
            )));
        }
    }
    if let (Some(min), Some(max)) = rating {
        if min > max {
            return Err(CollectionError::ContradictoryRules(format!(
                "rating ranges intersect to {min}..={max}"
            )));
        }
    }
    Ok(())
}

/// Composes rule sets into one flat set: `All` of `All`s and
/// `Any` of `Any`s concatenate (exact duplicates dropped, so
/// merging a set with itself is idempotent). Mixed modes cannot
/// be represented in the flat model and are rejected rather than
/// approximated. Every input and the result are strictly
/// validated, so composition can surface a contradiction the
/// inputs did not have alone. An empty `sets` slice is an error:
/// there is no identity element in the flat model (an empty
/// `All` would match the whole library).
pub fn compose_smart_rules(
    sets: &[SmartCollectionRules],
) -> CollectionResult<SmartCollectionRules> {
    let Some(first) = sets.first() else {
        return Err(ValidationError::EmptyField {
            field: "rule sets to compose",
        }
        .into());
    };
    let mut composed: Vec<SmartRule> = Vec::new();
    for set in sets {
        if set.match_mode != first.match_mode {
            return Err(CollectionError::MixedMatchModes);
        }
        validate_smart_rules_strict(set)?;
        for rule in &set.rules {
            if !composed.iter().any(|kept| rules_duplicate(kept, rule)) {
                composed.push(rule.clone());
            }
        }
    }
    if composed.len() > SMART_RULES_MAX {
        return Err(ValidationError::OutOfRange {
            field: "rules",
            value: format!("{} rules (max {SMART_RULES_MAX})", composed.len()),
        }
        .into());
    }
    let result = SmartCollectionRules::new(first.match_mode, composed);
    validate_smart_rules_strict(&result)?;
    Ok(result)
}

impl SmartCollectionRules {
    /// Builder op: appends `rule` if not already present
    /// (returns `false` for a duplicate). The resulting set is
    /// strictly validated; on error the set is unchanged.
    pub fn add_rule(&mut self, rule: SmartRule) -> CollectionResult<bool> {
        if self.rules.iter().any(|kept| rules_duplicate(kept, &rule)) {
            return Ok(false);
        }
        let mut candidate = self.clone();
        candidate.rules.push(rule);
        validate_smart_rules_strict(&candidate)?;
        *self = candidate;
        Ok(true)
    }

    /// Builder op: removes the rule at `index`. Removing the last
    /// rule is an error (an empty set is invalid — delete the
    /// collection instead); on error the set is unchanged.
    pub fn remove_rule(&mut self, index: usize) -> CollectionResult<SmartRule> {
        if index >= self.rules.len() {
            return Err(CollectionError::IndexOutOfRange {
                index,
                len: self.rules.len(),
            });
        }
        let mut candidate = self.clone();
        let removed = candidate.rules.remove(index);
        validate_smart_rules_strict(&candidate)?;
        *self = candidate;
        Ok(removed)
    }
}

/// One collection definition, either kind, without identity:
/// the unit of export/import and of cross-kind name checks.
/// Serialized tagged, e.g.
/// `{"kind":"manual","name":"Watchlist","items":[…]}` or
/// `{"kind":"smart","name":"90s sci-fi","rules":{…}}`.
/// Smart definitions have no description because the smart
/// table has none; adding one is a schema change, not a field
/// to silently drop on import.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CollectionDef {
    /// A manual, ordered list of items.
    Manual {
        /// Canonical display name.
        name: String,
        /// Canonical description, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        /// Member items in display order; no duplicates.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        items: Vec<MediaId>,
    },
    /// A smart collection: membership computed from rules.
    Smart {
        /// Canonical display name.
        name: String,
        /// The versioned rule set (smart.rs format).
        rules: SmartCollectionRules,
    },
}

impl CollectionDef {
    /// The definition's name (canonical if validated).
    pub fn name(&self) -> &str {
        match self {
            CollectionDef::Manual { name, .. } | CollectionDef::Smart { name, .. } => name,
        }
    }

    /// `true` for a smart definition.
    pub fn is_smart(&self) -> bool {
        matches!(self, CollectionDef::Smart { .. })
    }

    /// Builds a definition from a stored manual collection,
    /// canonicalizing name/description (legacy rows export
    /// clean) and rejecting duplicate/overflowing items.
    pub fn from_manual(collection: &Collection) -> CollectionResult<Self> {
        let def = CollectionDef::Manual {
            name: normalize_collection_name(&collection.name)?,
            description: normalize_collection_description(collection.description.as_deref())?,
            items: collection.item_ids.clone(),
        };
        def.validate()?;
        Ok(def)
    }

    /// Builds a definition from a stored smart collection's
    /// name + rules, canonicalizing the name.
    pub fn from_smart(name: &str, rules: SmartCollectionRules) -> CollectionResult<Self> {
        let def = CollectionDef::Smart {
            name: normalize_collection_name(name)?,
            rules,
        };
        def.validate()?;
        Ok(def)
    }

    /// Materializes a manual definition as a new [`Collection`]
    /// under `profile_id` with a fresh id. `None` for smart
    /// definitions (the DB layer stores those from name + rules).
    pub fn to_manual(&self, profile_id: Uuid) -> Option<Collection> {
        match self {
            CollectionDef::Manual {
                name,
                description,
                items,
            } => Some(Collection {
                id: Uuid::new_v4(),
                profile_id,
                name: name.clone(),
                description: description.clone(),
                item_ids: items.clone(),
            }),
            CollectionDef::Smart { .. } => None,
        }
    }

    /// Strict validation: canonical name (and description),
    /// ordered-set items within bounds, or a strictly valid
    /// rule set. Re-run after deserializing.
    pub fn validate(&self) -> CollectionResult<()> {
        match self {
            CollectionDef::Manual {
                name,
                description,
                items,
            } => {
                // Reuse the Collection invariants verbatim.
                Collection {
                    id: Uuid::nil(),
                    profile_id: Uuid::nil(),
                    name: name.clone(),
                    description: description.clone(),
                    item_ids: items.clone(),
                }
                .validate_invariants()
            }
            CollectionDef::Smart { name, rules } => {
                if normalize_collection_name(name)? != *name {
                    return Err(ValidationError::OutOfRange {
                        field: "collection name",
                        value: format!("{name:?} is not in canonical form"),
                    }
                    .into());
                }
                validate_smart_rules_strict(rules)
            }
        }
    }

    fn with_name(&self, name: String) -> Self {
        let mut renamed = self.clone();
        match &mut renamed {
            CollectionDef::Manual { name: slot, .. } | CollectionDef::Smart { name: slot, .. } => {
                *slot = name;
            }
        }
        renamed
    }
}

/// A versioned collections export document. See module docs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionsExport {
    /// Must equal [`COLLECTIONS_EXPORT_FORMAT`].
    pub format: String,
    /// Must equal [`COLLECTIONS_EXPORT_VERSION`].
    pub version: u32,
    /// Unix seconds when exported; informational only, never
    /// used to decide import behavior.
    pub exported_at_unix_secs: i64,
    /// Definitions in export order; names unique
    /// case-insensitively across both kinds.
    pub collections: Vec<CollectionDef>,
}

impl CollectionsExport {
    /// Builds a current-version export. Call
    /// [`validate`](Self::validate) before writing it out
    /// (definitions built via `from_manual`/`from_smart` are
    /// already valid individually; cross-name uniqueness is
    /// only checked here).
    pub fn new(exported_at_unix_secs: i64, collections: Vec<CollectionDef>) -> Self {
        Self {
            format: COLLECTIONS_EXPORT_FORMAT.to_owned(),
            version: COLLECTIONS_EXPORT_VERSION,
            exported_at_unix_secs,
            collections,
        }
    }

    /// Validates the whole document, fail-closed: format tag,
    /// version, bounds, every definition, and cross-kind name
    /// uniqueness. Re-run after deserializing untrusted input.
    pub fn validate(&self) -> CollectionResult<()> {
        if self.format != COLLECTIONS_EXPORT_FORMAT {
            return Err(CollectionError::UnsupportedExport(format!(
                "format {:?}, expected {COLLECTIONS_EXPORT_FORMAT:?}",
                self.format
            )));
        }
        if self.version != COLLECTIONS_EXPORT_VERSION {
            return Err(CollectionError::UnsupportedExport(format!(
                "version {}, this build understands {COLLECTIONS_EXPORT_VERSION}",
                self.version
            )));
        }
        if self.exported_at_unix_secs < 0 {
            return Err(ValidationError::OutOfRange {
                field: "exported_at_unix_secs",
                value: self.exported_at_unix_secs.to_string(),
            }
            .into());
        }
        if self.collections.len() > MAX_EXPORT_COLLECTIONS {
            return Err(ValidationError::OutOfRange {
                field: "collections",
                value: format!(
                    "{} collections (max {MAX_EXPORT_COLLECTIONS})",
                    self.collections.len()
                ),
            }
            .into());
        }
        let mut keys: Vec<String> = Vec::with_capacity(self.collections.len());
        let mut total_items = 0usize;
        for def in &self.collections {
            def.validate()?;
            let key = collection_name_key(def.name());
            if keys.contains(&key) {
                return Err(CollectionError::NameTaken {
                    name: def.name().to_owned(),
                });
            }
            keys.push(key);
            if let CollectionDef::Manual { items, .. } = def {
                total_items += items.len();
            }
        }
        if total_items > MAX_EXPORT_ITEMS {
            return Err(ValidationError::OutOfRange {
                field: "collection items",
                value: format!("{total_items} items (max {MAX_EXPORT_ITEMS})"),
            }
            .into());
        }
        Ok(())
    }
}

/// What [`plan_import`] does when an imported name already
/// exists in the target profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportConflictPolicy {
    /// Keep the existing collection; skip the imported one.
    Skip,
    /// Import under `Name (2)`, `Name (3)`, … — the first
    /// suffix that is free, truncating the base to fit the
    /// name bound.
    Rename,
    /// Reject the whole import on the first conflict.
    Fail,
}

/// The deterministic result of planning an import: definitions
/// to create (final names, export order) and names skipped
/// under [`ImportConflictPolicy::Skip`]. Nothing is written
/// until the caller applies the plan.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportPlan {
    /// Definitions to create in the target profile.
    pub to_create: Vec<CollectionDef>,
    /// Imported names skipped due to conflicts (Skip policy).
    pub skipped: Vec<String>,
}

/// Validates `export` and resolves its names against
/// `existing_names` (target profile, manual + smart) under
/// `policy`. Pure and deterministic: same inputs, same plan,
/// so the UI can preview exactly what applying it will do.
pub fn plan_import<'a>(
    export: &CollectionsExport,
    existing_names: impl IntoIterator<Item = &'a str>,
    policy: ImportConflictPolicy,
) -> CollectionResult<ImportPlan> {
    export.validate()?;
    let mut taken: Vec<String> = existing_names
        .into_iter()
        .map(collection_name_key)
        .collect();
    let mut plan = ImportPlan {
        to_create: Vec::new(),
        skipped: Vec::new(),
    };
    for def in &export.collections {
        let key = collection_name_key(def.name());
        if !taken.contains(&key) {
            taken.push(key);
            plan.to_create.push(def.clone());
            continue;
        }
        match policy {
            ImportConflictPolicy::Skip => plan.skipped.push(def.name().to_owned()),
            ImportConflictPolicy::Fail => {
                return Err(CollectionError::NameTaken {
                    name: def.name().to_owned(),
                });
            }
            ImportConflictPolicy::Rename => {
                let renamed = rename_until_free(def.name(), &taken);
                taken.push(collection_name_key(&renamed));
                plan.to_create.push(def.with_name(renamed));
            }
        }
    }
    Ok(plan)
}

/// First `base (n)` (n ≥ 2) whose key is not taken, truncating
/// the base so the result fits [`MAX_COLLECTION_NAME_CHARS`].
fn rename_until_free(base: &str, taken_keys: &[String]) -> String {
    for n in 2.. {
        let suffix = format!(" ({n})");
        let room = MAX_COLLECTION_NAME_CHARS - suffix.chars().count();
        let truncated: String = base.chars().take(room).collect();
        let candidate = format!("{}{suffix}", truncated.trim_end());
        if !taken_keys.contains(&collection_name_key(&candidate)) {
            return candidate;
        }
    }
    unreachable!("suffix counter is unbounded")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::MediaKind;

    fn id(external: &str) -> MediaId {
        MediaId::imdb(external).unwrap()
    }

    fn manual(name: &str, items: &[&str]) -> CollectionDef {
        CollectionDef::Manual {
            name: name.to_owned(),
            description: None,
            items: items.iter().map(|external| id(external)).collect(),
        }
    }

    fn smart(name: &str, rules: Vec<SmartRule>) -> CollectionDef {
        CollectionDef::Smart {
            name: name.to_owned(),
            rules: SmartCollectionRules::new(MatchMode::All, rules),
        }
    }

    #[test]
    fn name_normalization() {
        assert_eq!(
            normalize_collection_name("  Watch  List ").unwrap(),
            "Watch List"
        );
        assert_eq!(normalize_collection_name("a\tb\nc").unwrap(), "a b c");
        assert!(normalize_collection_name("   ").is_err());
        assert!(normalize_collection_name(&"x".repeat(81)).is_err());
        assert!(normalize_collection_name("bad\u{7}name").is_err());
        assert_eq!(collection_name_key("  WATCH list "), "watch list");
    }

    #[test]
    fn name_normalization_rejects_bidi_overrides_not_legitimate_marks() {
        // B-3/I-10: core is the single gate every write/import
        // path funnels through, so display-spoofing formatting
        // must fail here, not later at the DB — but the ban is
        // narrowed to embeddings/overrides, isolates, and the
        // purely invisible ZWSP/BOM. ZWNJ/ZWJ and the bidi marks
        // (ALM/LRM/RLM) are legitimate, meaning-bearing text.
        for c in [
            '\u{202a}', // LEFT-TO-RIGHT EMBEDDING
            '\u{202b}', // RIGHT-TO-LEFT EMBEDDING
            '\u{202c}', // POP DIRECTIONAL FORMATTING
            '\u{202d}', // LEFT-TO-RIGHT OVERRIDE
            '\u{202e}', // RIGHT-TO-LEFT OVERRIDE
            '\u{2066}', // LEFT-TO-RIGHT ISOLATE
            '\u{2067}', // RIGHT-TO-LEFT ISOLATE
            '\u{2068}', // FIRST STRONG ISOLATE
            '\u{2069}', // POP DIRECTIONAL ISOLATE
            '\u{200b}', // ZERO WIDTH SPACE
            '\u{feff}', // ZERO WIDTH NO-BREAK SPACE / BOM
        ] {
            assert!(
                normalize_collection_name(&format!("Evil{c}name")).is_err(),
                "U+{:04X} must be rejected",
                c as u32
            );
            assert!(
                normalize_collection_name(&c.to_string()).is_err(),
                "name of only U+{:04X} must be rejected",
                c as u32
            );
        }
        // The spoof from the audit probe, verbatim shape.
        assert!(normalize_collection_name("Evil\u{202e}txet").is_err());

        // I-10: a Persian name whose spelling requires ZWNJ
        // ("my films": فیلم + ZWNJ + های) is accepted verbatim,
        // not stripped or rejected.
        let persian = "فیلم\u{200c}های من";
        assert_eq!(normalize_collection_name(persian).unwrap(), persian);
        // ZWJ and the marks users fix punctuation placement with
        // in mixed-direction names are likewise kept.
        for name in [
            "a\u{200d}b",         // ZERO WIDTH JOINER
            "\u{061c}فيلم",       // ARABIC LETTER MARK
            "فيلم\u{200f}!",      // RIGHT-TO-LEFT MARK
            "Watch\u{200e} list", // LEFT-TO-RIGHT MARK
            "Watch\u{2060}list",  // WORD JOINER
        ] {
            assert_eq!(
                normalize_collection_name(name).unwrap(),
                name,
                "{name:?} must be accepted verbatim"
            );
        }
        // …but a name made only of invisible marks/joiners looks
        // empty and stays rejected.
        for c in ['\u{061c}', '\u{200c}', '\u{200d}', '\u{200e}', '\u{200f}'] {
            assert!(
                normalize_collection_name(&format!(" {c} ")).is_err(),
                "name of only U+{:04X} must be rejected",
                c as u32
            );
        }
        // Plain RTL-script names without formatting controls are
        // legitimate and must keep passing.
        assert_eq!(normalize_collection_name("فيلم").unwrap(), "فيلم");
        assert_eq!(normalize_collection_name("סרט").unwrap(), "סרט");
    }

    #[test]
    fn description_normalization() {
        assert_eq!(normalize_collection_description(None).unwrap(), None);
        assert_eq!(normalize_collection_description(Some("  ")).unwrap(), None);
        assert_eq!(
            normalize_collection_description(Some(" hi\nthere ")).unwrap(),
            Some("hi\nthere".to_owned())
        );
        assert!(normalize_collection_description(Some(&"x".repeat(501))).is_err());
    }

    #[test]
    fn name_uniqueness_is_cross_kind_and_case_insensitive() {
        // Existing manual "Watchlist" blocks a smart " watchlist ".
        let existing = ["Watchlist", "90s Sci-Fi"];
        assert!(matches!(
            ensure_name_available(existing, " watchlist ", None),
            Err(CollectionError::NameTaken { .. })
        ));
        assert_eq!(
            ensure_name_available(existing, "Comfort Films", None).unwrap(),
            "Comfort Films"
        );
        // Renaming may keep / re-case its own name.
        assert_eq!(
            ensure_name_available(existing, "WATCHLIST", Some("Watchlist")).unwrap(),
            "WATCHLIST"
        );
        assert!(ensure_name_available(existing, "90s sci-fi", Some("Watchlist")).is_err());
    }

    #[test]
    fn collection_crud_invariants() {
        let profile = Uuid::new_v4();
        let mut collection = Collection::new(profile, "Watchlist");
        assert!(collection.validate_invariants().is_ok());
        collection
            .set_description(Some("  films to rewatch "))
            .unwrap();
        assert_eq!(collection.description.as_deref(), Some("films to rewatch"));

        assert!(collection.insert_item(0, id("tt0000002")).unwrap());
        assert!(collection.insert_item(0, id("tt0000001")).unwrap());
        assert!(collection.insert_item(2, id("tt0000003")).unwrap());
        // Duplicate insert is a no-op, not a reorder.
        assert!(!collection.insert_item(0, id("tt0000003")).unwrap());
        assert!(matches!(
            collection.insert_item(9, id("tt0000004")),
            Err(CollectionError::IndexOutOfRange { .. })
        ));
        let order: Vec<&str> = collection
            .item_ids
            .iter()
            .map(|item| item.external_id.as_str())
            .collect();
        assert_eq!(order, ["tt0000001", "tt0000002", "tt0000003"]);

        assert!(collection.move_item(2, 0).unwrap());
        assert!(!collection.move_item(0, 0).unwrap());
        assert!(collection.move_item_to(&id("tt0000002"), 0).unwrap());
        assert!(!collection.move_item_to(&id("tt9999999"), 0).unwrap());
        let order: Vec<&str> = collection
            .item_ids
            .iter()
            .map(|item| item.external_id.as_str())
            .collect();
        assert_eq!(order, ["tt0000002", "tt0000003", "tt0000001"]);
        assert!(collection.validate_invariants().is_ok());

        // Non-canonical stored values fail the write-path gate.
        let mut legacy = Collection::new(profile, "  Watchlist ");
        assert!(legacy.validate_invariants().is_err());
        legacy.rename("Watchlist", ["90s Sci-Fi"]).unwrap();
        assert!(legacy.validate_invariants().is_ok());
        legacy.item_ids = vec![id("tt0000001"), id("tt0000001")];
        assert!(legacy.validate_invariants().is_err());
    }

    #[test]
    fn strict_rules_reject_duplicates_and_contradictions() {
        let set = |mode, rules| SmartCollectionRules::new(mode, rules);
        // Duplicate genre, differing only by case/spacing.
        assert!(validate_smart_rules_strict(&set(
            MatchMode::Any,
            vec![
                SmartRule::Genre {
                    genre: "Drama".into(),
                    negated: false
                },
                SmartRule::Genre {
                    genre: " drama ".into(),
                    negated: false
                },
            ],
        ))
        .is_err());
        // Contradictions under All…
        for rules in [
            vec![
                SmartRule::Favorite { value: true },
                SmartRule::Favorite { value: false },
            ],
            vec![
                SmartRule::Genre {
                    genre: "Horror".into(),
                    negated: false,
                },
                SmartRule::Genre {
                    genre: "horror".into(),
                    negated: true,
                },
            ],
            vec![
                SmartRule::Kind {
                    kinds: vec![MediaKind::Movie],
                },
                SmartRule::Kind {
                    kinds: vec![MediaKind::Series],
                },
            ],
            vec![
                SmartRule::Year {
                    min: Some(2000),
                    max: None,
                },
                SmartRule::Year {
                    min: None,
                    max: Some(1990),
                },
            ],
            vec![
                SmartRule::Rating {
                    min: Some(8.0),
                    max: None,
                },
                SmartRule::Rating {
                    min: None,
                    max: Some(7.0),
                },
            ],
        ] {
            assert!(
                validate_smart_rules_strict(&set(MatchMode::All, rules.clone())).is_err(),
                "{rules:?}"
            );
            // …are meaningful under Any.
            assert!(validate_smart_rules_strict(&set(MatchMode::Any, rules)).is_ok());
        }
        // Overlapping ranges / kinds / distinct genres are fine.
        assert!(validate_smart_rules_strict(&set(
            MatchMode::All,
            vec![
                SmartRule::Year {
                    min: Some(1990),
                    max: Some(1999)
                },
                SmartRule::Year {
                    min: Some(1995),
                    max: None
                },
                SmartRule::Kind {
                    kinds: vec![MediaKind::Movie, MediaKind::Series]
                },
                SmartRule::Kind {
                    kinds: vec![MediaKind::Movie]
                },
                SmartRule::Genre {
                    genre: "Drama".into(),
                    negated: false
                },
                SmartRule::Genre {
                    genre: "Horror".into(),
                    negated: true
                },
            ],
        ))
        .is_ok());
    }

    #[test]
    fn compose_and_builder_ops() {
        let a = SmartCollectionRules::new(
            MatchMode::All,
            vec![SmartRule::Genre {
                genre: "Sci-Fi".into(),
                negated: false,
            }],
        );
        let b = SmartCollectionRules::new(
            MatchMode::All,
            vec![
                SmartRule::Genre {
                    genre: "sci-fi".into(),
                    negated: false,
                },
                SmartRule::Favorite { value: true },
            ],
        );
        let composed = compose_smart_rules(&[a.clone(), b]).unwrap();
        assert_eq!(composed.rules.len(), 2); // duplicate dropped
                                             // Idempotent.
        assert_eq!(compose_smart_rules(&[a.clone(), a.clone()]).unwrap(), a);
        // Mixed modes and empty input cannot flatten.
        let any =
            SmartCollectionRules::new(MatchMode::Any, vec![SmartRule::Favorite { value: true }]);
        assert!(matches!(
            compose_smart_rules(&[a.clone(), any]),
            Err(CollectionError::MixedMatchModes)
        ));
        assert!(compose_smart_rules(&[]).is_err());
        // Composition can create a contradiction neither input had.
        let not_fav =
            SmartCollectionRules::new(MatchMode::All, vec![SmartRule::Favorite { value: false }]);
        let fav =
            SmartCollectionRules::new(MatchMode::All, vec![SmartRule::Favorite { value: true }]);
        assert!(compose_smart_rules(&[fav, not_fav]).is_err());

        let mut rules = a;
        assert!(!rules
            .add_rule(SmartRule::Genre {
                genre: "SCI-FI".into(),
                negated: false
            })
            .unwrap());
        assert!(rules.add_rule(SmartRule::Favorite { value: true }).unwrap());
        // A contradicting add fails and leaves the set unchanged.
        let before = rules.clone();
        assert!(rules
            .add_rule(SmartRule::Favorite { value: false })
            .is_err());
        assert_eq!(rules, before);
        assert_eq!(
            rules.remove_rule(1).unwrap(),
            SmartRule::Favorite { value: true }
        );
        // Last rule cannot be removed.
        assert!(rules.remove_rule(0).is_err());
        assert_eq!(rules.rules.len(), 1);
    }

    #[test]
    fn export_round_trip_and_fail_closed() {
        let export = CollectionsExport::new(
            1_700_000_000,
            vec![
                manual("Watchlist", &["tt0000001", "tt0000002"]),
                smart(
                    "90s Sci-Fi",
                    vec![
                        SmartRule::Genre {
                            genre: "Sci-Fi".into(),
                            negated: false,
                        },
                        SmartRule::Year {
                            min: Some(1990),
                            max: Some(1999),
                        },
                    ],
                ),
            ],
        );
        assert!(export.validate().is_ok());
        let json = serde_json::to_string(&export).unwrap();
        assert!(json.contains("\"kind\":\"manual\""));
        assert!(json.contains("\"kind\":\"smart\""));
        let back: CollectionsExport = serde_json::from_str(&json).unwrap();
        assert_eq!(back, export);

        // Unknown version / format / field: whole document rejected.
        let mut future = export.clone();
        future.version = COLLECTIONS_EXPORT_VERSION + 1;
        assert!(matches!(
            future.validate(),
            Err(CollectionError::UnsupportedExport(_))
        ));
        let mut wrong_format = export.clone();
        wrong_format.format = "someone-else/collections".into();
        assert!(wrong_format.validate().is_err());
        let unknown_field = json.replacen('{', "{\"surprise\":true,", 1);
        assert!(serde_json::from_str::<CollectionsExport>(&unknown_field).is_err());
        // Cross-kind duplicate names inside one document.
        let dup = CollectionsExport::new(
            0,
            vec![
                manual("Watchlist", &[]),
                smart("watchlist", vec![SmartRule::Favorite { value: true }]),
            ],
        );
        assert!(matches!(
            dup.validate(),
            Err(CollectionError::NameTaken { .. })
        ));
        // Duplicate items / non-canonical name in a definition.
        assert!(manual("Watchlist", &["tt0000001", "tt0000001"])
            .validate()
            .is_err());
        assert!(manual(" Watchlist ", &[]).validate().is_err());
    }

    #[test]
    fn import_planning_policies() {
        let export = CollectionsExport::new(
            0,
            vec![
                manual("Watchlist", &["tt0000001"]),
                smart("Comfort", vec![SmartRule::Favorite { value: true }]),
                manual("New List", &[]),
            ],
        );
        let existing = ["watchlist", "Comfort (2)"];

        let skip = plan_import(&export, existing, ImportConflictPolicy::Skip).unwrap();
        assert_eq!(skip.skipped, ["Watchlist"]);
        let created: Vec<&str> = skip.to_create.iter().map(CollectionDef::name).collect();
        assert_eq!(created, ["Comfort", "New List"]);

        // "Comfort" itself is free (only "Comfort (2)" exists);
        // "Watchlist" renames to the first free suffix.
        let rename = plan_import(&export, existing, ImportConflictPolicy::Rename).unwrap();
        let created: Vec<&str> = rename.to_create.iter().map(CollectionDef::name).collect();
        assert_eq!(created, ["Watchlist (2)", "Comfort", "New List"]);
        assert!(rename.skipped.is_empty());
        for def in &rename.to_create {
            assert!(def.validate().is_ok());
        }

        assert!(matches!(
            plan_import(&export, existing, ImportConflictPolicy::Fail),
            Err(CollectionError::NameTaken { .. })
        ));
        // No conflicts: plan is the export verbatim, any policy.
        let clean = plan_import(&export, ["Other"], ImportConflictPolicy::Fail).unwrap();
        assert_eq!(clean.to_create, export.collections);
    }

    #[test]
    fn import_rename_truncates_to_name_bound() {
        let long = "x".repeat(MAX_COLLECTION_NAME_CHARS);
        let export = CollectionsExport::new(0, vec![manual(&long, &[])]);
        let plan = plan_import(&export, [long.as_str()], ImportConflictPolicy::Rename).unwrap();
        let renamed = plan.to_create[0].name();
        assert_eq!(renamed.chars().count(), MAX_COLLECTION_NAME_CHARS);
        assert!(renamed.ends_with(" (2)"));
        assert!(plan.to_create[0].validate().is_ok());
    }

    #[test]
    fn def_conversions() {
        let profile = Uuid::new_v4();
        let mut stored = Collection::new(profile, "  Watchlist ");
        stored.description = Some("  later ".into());
        stored.item_ids = vec![id("tt0000001")];
        // Legacy rows export canonical.
        let def = CollectionDef::from_manual(&stored).unwrap();
        assert_eq!(def.name(), "Watchlist");
        let materialized = def.to_manual(profile).unwrap();
        assert_ne!(materialized.id, stored.id); // fresh identity
        assert_eq!(materialized.profile_id, profile);
        assert_eq!(materialized.description.as_deref(), Some("later"));
        assert!(materialized.validate_invariants().is_ok());

        let smart_def = CollectionDef::from_smart(
            " Favs ",
            SmartCollectionRules::new(MatchMode::All, vec![SmartRule::Favorite { value: true }]),
        )
        .unwrap();
        assert!(smart_def.is_smart());
        assert_eq!(smart_def.name(), "Favs");
        assert!(smart_def.to_manual(profile).is_none());
    }
}
