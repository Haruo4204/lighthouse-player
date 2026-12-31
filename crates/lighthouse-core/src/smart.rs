//! Smart collections: a saved rule set evaluated over the local
//! library. Pure types + evaluation, no I/O.
//!
//! A smart collection is a *query*, not a list: membership is
//! computed at read time from [`SmartCollectionRules`] and never
//! materialized, so finishing or favoriting a title changes
//! membership with zero bookkeeping. Evaluation is local-only by
//! construction — this module sees only the candidate facts
//! `lighthouse-db` assembled from the profile's own library rows, and
//! nothing here can call an addon or a catalog.
//!
//! Deliberately minimal (swarm doc 17, shaved): a flat rule list
//! with one combinator ([`MatchMode::All`] / [`MatchMode::Any`]),
//! no nested groups, no sort/limit in the rule set (the DB returns
//! a deterministic title order), and only predicates backed by
//! columns that exist today: genre, kind, year, rating, finished,
//! unfinished, favorite. Fields with no backing data (runtime,
//! cast, user rating, …) get a variant when the data exists, not
//! before.
//!
//! # Semantics that must not drift
//!
//! - **Finished / unfinished** reuse the core clamp
//!   ([`crate::is_finished`]) via the candidate facts: *finished*
//!   means some progress/history record for the title is finished;
//!   *unfinished* means some record has started but not finished
//!   (`position > 0` and not finished). A series can be both (one
//!   episode finished, another started) — the same answer the
//!   Library Watched/Unfinished filters give. Unwatched is neither.
//! - **Unknown metadata never matches a positive claim.** A title
//!   with no year/rating is excluded by a year/rating range; a
//!   title with no genres is excluded by `Genre is X` but included
//!   by `Genre is not X` (provably not tagged X).
//! - **Fail closed on the future.** Unknown `version`, unknown rule
//!   `type`, or unknown fields are errors, never partially
//!   evaluated: silently dropping a `Genre is not Horror` rule
//!   would show horror films, which is a correctness bug, not
//!   degradation. [`SmartCollectionRules::validate`] must be re-run
//!   after deserializing (serde bypasses constructors, the usual
//!   convention in this crate). Evaluation enforces this itself:
//!   [`evaluate_smart_rules`], [`SmartCollectionRules::matches`],
//!   and [`SmartRule::matches`] validate first and match *nothing*
//!   for an invalid set/rule (empty `All` included — no vacuous
//!   truth), so no caller can accidentally evaluate an unvalidated
//!   set broadly. Callers that need the reason still call
//!   `validate` and surface its error.

use serde::{Deserialize, Serialize};

use crate::{MediaItem, MediaKind, ValidationError, ValidationResult};

/// The only rule-set version this build understands.
pub const SMART_RULES_VERSION: u32 = 1;
/// Maximum rules in one smart collection. Bounds builder UI and
/// evaluation cost; anything needing more is two collections.
pub const SMART_RULES_MAX: usize = 16;

/// How the rules in a set combine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchMode {
    /// Every rule must match ("Match all").
    All,
    /// At least one rule must match ("Match any").
    Any,
}

/// One predicate over a library title. Serialized as tagged JSON,
/// e.g. `{"type":"genre","genre":"Sci-Fi","negated":false}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum SmartRule {
    /// Genre label, matched case-insensitively after trimming.
    /// `negated` is "is not" (titles with no genres match it).
    Genre {
        /// Genre label, e.g. `"Sci-Fi"`.
        genre: String,
        /// `true` for "is not".
        #[serde(default)]
        negated: bool,
    },
    /// Kind is any of these (non-empty, no duplicates).
    Kind {
        /// Accepted kinds.
        kinds: Vec<MediaKind>,
    },
    /// Release year within the inclusive range; at least one bound.
    /// Titles with unknown year never match.
    Year {
        /// Earliest year (inclusive), if bounded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min: Option<u16>,
        /// Latest year (inclusive), if bounded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<u16>,
    },
    /// Community rating (0.0–10.0, the provider's score, not the
    /// user's) within the inclusive range; at least one bound.
    /// Titles with unknown rating never match.
    Rating {
        /// Lowest rating (inclusive), if bounded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min: Option<f32>,
        /// Highest rating (inclusive), if bounded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<f32>,
    },
    /// Finished state equals `value` (see module docs).
    Finished {
        /// `true`: has a finished record; `false`: has none.
        #[serde(default = "default_true")]
        value: bool,
    },
    /// Unfinished (started, not finished) state equals `value`.
    Unfinished {
        /// `true`: has a started-unfinished record; `false`: none.
        #[serde(default = "default_true")]
        value: bool,
    },
    /// Favorite state equals `value`.
    Favorite {
        /// `true`: favorited by the profile; `false`: not.
        #[serde(default = "default_true")]
        value: bool,
    },
}

fn default_true() -> bool {
    true
}

impl SmartRule {
    /// Validates this rule's own bounds (see module docs).
    pub fn validate(&self) -> ValidationResult<()> {
        match self {
            SmartRule::Genre { genre, .. } => {
                let trimmed = genre.trim();
                if trimmed.is_empty() {
                    return Err(ValidationError::EmptyField { field: "genre" });
                }
                if trimmed.chars().count() > 64 {
                    return Err(ValidationError::OutOfRange {
                        field: "genre",
                        value: format!("{} chars (max 64)", trimmed.chars().count()),
                    });
                }
            }
            SmartRule::Kind { kinds } => {
                if kinds.is_empty() {
                    return Err(ValidationError::EmptyField { field: "kinds" });
                }
                for (index, kind) in kinds.iter().enumerate() {
                    if kinds[..index].contains(kind) {
                        return Err(ValidationError::OutOfRange {
                            field: "kinds",
                            value: format!("duplicate kind: {kind}"),
                        });
                    }
                }
            }
            SmartRule::Year { min, max } => {
                if min.is_none() && max.is_none() {
                    return Err(ValidationError::EmptyField {
                        field: "year range",
                    });
                }
                for bound in [min, max].into_iter().flatten() {
                    if !(1888..=2100).contains(bound) {
                        return Err(ValidationError::OutOfRange {
                            field: "year",
                            value: bound.to_string(),
                        });
                    }
                }
                if let (Some(min), Some(max)) = (min, max) {
                    if min > max {
                        return Err(ValidationError::OutOfRange {
                            field: "year range",
                            value: format!("{min}..={max}"),
                        });
                    }
                }
            }
            SmartRule::Rating { min, max } => {
                if min.is_none() && max.is_none() {
                    return Err(ValidationError::EmptyField {
                        field: "rating range",
                    });
                }
                for bound in [min, max].into_iter().flatten() {
                    if !bound.is_finite() || !(0.0..=10.0).contains(bound) {
                        return Err(ValidationError::OutOfRange {
                            field: "rating",
                            value: bound.to_string(),
                        });
                    }
                }
                if let (Some(min), Some(max)) = (min, max) {
                    if min > max {
                        return Err(ValidationError::OutOfRange {
                            field: "rating range",
                            value: format!("{min}..={max}"),
                        });
                    }
                }
            }
            SmartRule::Finished { .. }
            | SmartRule::Unfinished { .. }
            | SmartRule::Favorite { .. } => {}
        }
        Ok(())
    }

    /// Whether this single rule matches a candidate. An invalid
    /// rule (blank genre, unbounded year/rating range, …) matches
    /// nothing — fail closed, module docs.
    pub fn matches(&self, candidate: &SmartCandidate) -> bool {
        self.validate().is_ok() && self.matches_unchecked(candidate)
    }

    /// [`matches`](Self::matches) without validation; only for
    /// callers that already validated the whole rule set.
    fn matches_unchecked(&self, candidate: &SmartCandidate) -> bool {
        let item = &candidate.item;
        match self {
            SmartRule::Genre { genre, negated } => {
                let needle = genre.trim().to_lowercase();
                let present = item
                    .genres
                    .iter()
                    .any(|label| label.trim().to_lowercase() == needle);
                present != *negated
            }
            SmartRule::Kind { kinds } => kinds.contains(&item.kind),
            SmartRule::Year { min, max } => match item.year {
                Some(year) => {
                    min.is_none_or(|min| year >= min) && max.is_none_or(|max| year <= max)
                }
                None => false,
            },
            SmartRule::Rating { min, max } => match item.rating {
                Some(rating) => {
                    rating.is_finite()
                        && min.is_none_or(|min| rating >= min)
                        && max.is_none_or(|max| rating <= max)
                }
                None => false,
            },
            SmartRule::Finished { value } => candidate.has_finished == *value,
            SmartRule::Unfinished { value } => candidate.has_unfinished == *value,
            SmartRule::Favorite { value } => candidate.is_favorite == *value,
        }
    }
}

/// A versioned, flat rule set: the whole definition of a smart
/// collection besides its name. Stored as JSON in
/// `smart_collections.rules_json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmartCollectionRules {
    /// Rule-set format version; must equal [`SMART_RULES_VERSION`].
    pub version: u32,
    /// "Match all" or "Match any".
    pub match_mode: MatchMode,
    /// 1..=[`SMART_RULES_MAX`] rules.
    pub rules: Vec<SmartRule>,
}

impl SmartCollectionRules {
    /// Creates a current-version rule set. Call
    /// [`validate`](Self::validate) before persisting (the DB layer
    /// does); construction alone does not check bounds.
    pub fn new(match_mode: MatchMode, rules: Vec<SmartRule>) -> Self {
        Self {
            version: SMART_RULES_VERSION,
            match_mode,
            rules,
        }
    }

    /// Validates version, rule count, and every rule. Re-run after
    /// deserializing stored JSON — an unknown version fails here
    /// (fail closed, module docs).
    pub fn validate(&self) -> ValidationResult<()> {
        if self.version != SMART_RULES_VERSION {
            return Err(ValidationError::OutOfRange {
                field: "smart collection rules version",
                value: self.version.to_string(),
            });
        }
        if self.rules.is_empty() {
            return Err(ValidationError::EmptyField { field: "rules" });
        }
        if self.rules.len() > SMART_RULES_MAX {
            return Err(ValidationError::OutOfRange {
                field: "rules",
                value: format!("{} rules (max {SMART_RULES_MAX})", self.rules.len()),
            });
        }
        for rule in &self.rules {
            rule.validate()?;
        }
        Ok(())
    }

    /// Whether a candidate title belongs to this collection. An
    /// invalid rule set (unknown version, empty, any invalid rule)
    /// matches nothing — fail closed, module docs; in particular
    /// an empty `All` set does not match everything by vacuous
    /// truth.
    pub fn matches(&self, candidate: &SmartCandidate) -> bool {
        self.validate().is_ok() && self.matches_unchecked(candidate)
    }

    /// [`matches`](Self::matches) without validation; only for
    /// callers that already validated this set.
    fn matches_unchecked(&self, candidate: &SmartCandidate) -> bool {
        match self.match_mode {
            MatchMode::All => self
                .rules
                .iter()
                .all(|rule| rule.matches_unchecked(candidate)),
            MatchMode::Any => self
                .rules
                .iter()
                .any(|rule| rule.matches_unchecked(candidate)),
        }
    }
}

/// One library title plus the profile-scoped facts rules read.
/// Assembled by `lighthouse-db` from the profile's library union
/// (favorites, manual collection items, progress, history,
/// downloads); core only evaluates.
#[derive(Debug, Clone, PartialEq)]
pub struct SmartCandidate {
    /// The title's catalog metadata.
    pub item: MediaItem,
    /// Favorited by the owning profile.
    pub is_favorite: bool,
    /// Some progress/history record for this title is finished
    /// (core clamp; for a series, some episode).
    pub has_finished: bool,
    /// Some progress/history record has started but not finished.
    /// Can be true together with `has_finished` (series mid-season,
    /// movie rewatch in progress).
    pub has_unfinished: bool,
}

impl SmartCandidate {
    /// A candidate with no profile facts set (unwatched, not a
    /// favorite); set the public fields as needed.
    pub fn new(item: MediaItem) -> Self {
        Self {
            item,
            is_favorite: false,
            has_finished: false,
            has_unfinished: false,
        }
    }
}

/// Filters candidates to the titles matching `rules`, preserving
/// candidate order (the DB supplies a deterministic title order).
/// Validates `rules` once up front: an invalid set (unknown
/// version, empty `All`/`Any`, any invalid rule) matches nothing
/// and yields an empty vec — fail closed, module docs. Callers
/// that must distinguish "invalid" from "no matches" call
/// [`SmartCollectionRules::validate`] themselves (the DB layer
/// does, and surfaces it as an error).
pub fn evaluate_smart_rules<'a>(
    rules: &SmartCollectionRules,
    candidates: impl IntoIterator<Item = &'a SmartCandidate>,
) -> Vec<&'a MediaItem> {
    if rules.validate().is_err() {
        return Vec::new();
    }
    candidates
        .into_iter()
        .filter(|candidate| rules.matches_unchecked(candidate))
        .map(|candidate| &candidate.item)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MediaId;

    fn candidate(
        external_id: &str,
        kind: MediaKind,
        year: Option<u16>,
        rating: Option<f32>,
        genres: &[&str],
    ) -> SmartCandidate {
        let mut item = MediaItem::new(MediaId::imdb(external_id).unwrap(), kind, "Title");
        item.year = year;
        item.rating = rating;
        item.genres = genres.iter().map(|genre| (*genre).to_owned()).collect();
        SmartCandidate::new(item)
    }

    #[test]
    fn match_all_and_any() {
        let mut scifi = candidate(
            "tt0000001",
            MediaKind::Movie,
            Some(1999),
            Some(8.7),
            &["Sci-Fi"],
        );
        scifi.is_favorite = true;
        let drama = candidate(
            "tt0000002",
            MediaKind::Movie,
            Some(1999),
            Some(8.7),
            &["Drama"],
        );

        let all = SmartCollectionRules::new(
            MatchMode::All,
            vec![
                SmartRule::Genre {
                    genre: "sci-fi".into(),
                    negated: false,
                },
                SmartRule::Favorite { value: true },
            ],
        );
        assert!(all.matches(&scifi));
        assert!(!all.matches(&drama));

        let any = SmartCollectionRules::new(
            MatchMode::Any,
            vec![
                SmartRule::Genre {
                    genre: "Sci-Fi".into(),
                    negated: false,
                },
                SmartRule::Genre {
                    genre: "Drama".into(),
                    negated: false,
                },
            ],
        );
        assert!(any.matches(&scifi));
        assert!(any.matches(&drama));
    }

    #[test]
    fn null_metadata_semantics() {
        let unknown = candidate("tt0000001", MediaKind::Movie, None, None, &[]);
        // Positive claims exclude unknown metadata…
        assert!(!SmartRule::Year {
            min: Some(1990),
            max: None
        }
        .matches(&unknown));
        assert!(!SmartRule::Rating {
            min: Some(7.0),
            max: None
        }
        .matches(&unknown));
        assert!(!SmartRule::Genre {
            genre: "Drama".into(),
            negated: false
        }
        .matches(&unknown));
        // …provable absences include it.
        assert!(SmartRule::Genre {
            genre: "Drama".into(),
            negated: true
        }
        .matches(&unknown));
        assert!(SmartRule::Favorite { value: false }.matches(&unknown));
        assert!(SmartRule::Finished { value: false }.matches(&unknown));
    }

    #[test]
    fn ranges_are_inclusive_and_kind_is_any_of() {
        let film = candidate("tt0000001", MediaKind::Movie, Some(1990), Some(7.0), &[]);
        assert!(SmartRule::Year {
            min: Some(1990),
            max: Some(1990)
        }
        .matches(&film));
        assert!(!SmartRule::Year {
            min: Some(1991),
            max: None
        }
        .matches(&film));
        assert!(SmartRule::Rating {
            min: None,
            max: Some(7.0)
        }
        .matches(&film));
        assert!(!SmartRule::Rating {
            min: Some(7.1),
            max: None
        }
        .matches(&film));
        assert!(SmartRule::Kind {
            kinds: vec![MediaKind::Movie, MediaKind::Series]
        }
        .matches(&film));
        assert!(!SmartRule::Kind {
            kinds: vec![MediaKind::Series]
        }
        .matches(&film));
    }

    #[test]
    fn finished_and_unfinished_can_both_hold() {
        // Series: S1 finished, S2E4 half-watched.
        let mut show = candidate("tt0000001", MediaKind::Series, Some(2008), None, &["Drama"]);
        show.has_finished = true;
        show.has_unfinished = true;
        assert!(SmartRule::Finished { value: true }.matches(&show));
        assert!(SmartRule::Unfinished { value: true }.matches(&show));
        assert!(!SmartRule::Finished { value: false }.matches(&show));

        // Unwatched is neither.
        let fresh = candidate("tt0000002", MediaKind::Movie, None, None, &[]);
        assert!(!SmartRule::Finished { value: true }.matches(&fresh));
        assert!(!SmartRule::Unfinished { value: true }.matches(&fresh));
    }

    #[test]
    fn validation_rejects_bad_rule_sets() {
        let ok = SmartCollectionRules::new(
            MatchMode::All,
            vec![SmartRule::Genre {
                genre: "Sci-Fi".into(),
                negated: false,
            }],
        );
        assert!(ok.validate().is_ok());

        let mut future = ok.clone();
        future.version = SMART_RULES_VERSION + 1;
        assert!(future.validate().is_err());

        assert!(SmartCollectionRules::new(MatchMode::All, vec![])
            .validate()
            .is_err());
        let too_many = SmartCollectionRules::new(
            MatchMode::All,
            vec![SmartRule::Favorite { value: true }; SMART_RULES_MAX + 1],
        );
        assert!(too_many.validate().is_err());

        for rule in [
            SmartRule::Genre {
                genre: "  ".into(),
                negated: false,
            },
            SmartRule::Genre {
                genre: "x".repeat(65),
                negated: false,
            },
            SmartRule::Kind { kinds: vec![] },
            SmartRule::Kind {
                kinds: vec![MediaKind::Movie, MediaKind::Movie],
            },
            SmartRule::Year {
                min: None,
                max: None,
            },
            SmartRule::Year {
                min: Some(1800),
                max: None,
            },
            SmartRule::Year {
                min: Some(2000),
                max: Some(1990),
            },
            SmartRule::Rating {
                min: None,
                max: None,
            },
            SmartRule::Rating {
                min: Some(f32::NAN),
                max: None,
            },
            SmartRule::Rating {
                min: Some(11.0),
                max: None,
            },
            SmartRule::Rating {
                min: Some(9.0),
                max: Some(8.0),
            },
        ] {
            assert!(rule.validate().is_err(), "{rule:?}");
        }
    }

    #[test]
    fn serde_round_trip_and_fail_closed_on_unknown() {
        let rules = SmartCollectionRules::new(
            MatchMode::Any,
            vec![
                SmartRule::Genre {
                    genre: "Sci-Fi".into(),
                    negated: true,
                },
                SmartRule::Year {
                    min: Some(1990),
                    max: Some(1999),
                },
                SmartRule::Rating {
                    min: Some(8.0),
                    max: None,
                },
                SmartRule::Kind {
                    kinds: vec![MediaKind::Movie],
                },
                SmartRule::Finished { value: true },
                SmartRule::Unfinished { value: false },
                SmartRule::Favorite { value: true },
            ],
        );
        let json = serde_json::to_string(&rules).unwrap();
        let back: SmartCollectionRules = serde_json::from_str(&json).unwrap();
        assert_eq!(back, rules);
        assert!(back.validate().is_ok());

        // Unknown rule type / unknown field: parse error, never a
        // partially evaluated set.
        let unknown_rule =
            r#"{"version":1,"match_mode":"all","rules":[{"type":"director","name":"x"}]}"#;
        assert!(serde_json::from_str::<SmartCollectionRules>(unknown_rule).is_err());
        let unknown_field = r#"{"version":1,"match_mode":"all","rules":[],"sort":"title"}"#;
        assert!(serde_json::from_str::<SmartCollectionRules>(unknown_field).is_err());
        // Unknown version parses but fails validation.
        let future =
            r#"{"version":2,"match_mode":"all","rules":[{"type":"favorite","value":true}]}"#;
        let parsed: SmartCollectionRules = serde_json::from_str(future).unwrap();
        assert!(parsed.validate().is_err());
        // Omitted `value`/`negated` default to the positive claim.
        let minimal = r#"{"version":1,"match_mode":"all","rules":[{"type":"favorite"},{"type":"genre","genre":"Drama"}]}"#;
        let parsed: SmartCollectionRules = serde_json::from_str(minimal).unwrap();
        assert_eq!(
            parsed.rules,
            vec![
                SmartRule::Favorite { value: true },
                SmartRule::Genre {
                    genre: "Drama".into(),
                    negated: false
                },
            ]
        );
    }

    #[test]
    fn evaluate_preserves_candidate_order() {
        let candidates = vec![
            candidate("tt0000002", MediaKind::Movie, Some(2001), None, &["Drama"]),
            candidate("tt0000001", MediaKind::Movie, Some(1999), None, &["Drama"]),
            candidate("tt0000003", MediaKind::Movie, Some(2005), None, &["Comedy"]),
        ];
        let rules = SmartCollectionRules::new(
            MatchMode::All,
            vec![SmartRule::Genre {
                genre: "Drama".into(),
                negated: false,
            }],
        );
        let items = evaluate_smart_rules(&rules, &candidates);
        let ids: Vec<&str> = items
            .iter()
            .map(|item| item.id.external_id.as_str())
            .collect();
        assert_eq!(ids, ["tt0000002", "tt0000001"]);
    }

    #[test]
    fn evaluation_fails_closed_on_invalid_rule_sets() {
        // STAT-7: sets that fail validate() must match nothing via
        // the public evaluation entry points, not match broadly.
        let mut cand = candidate(
            "tt0000001",
            MediaKind::Movie,
            Some(1999),
            Some(8.0),
            &["Drama"],
        );
        cand.is_favorite = true;

        let mut future =
            SmartCollectionRules::new(MatchMode::All, vec![SmartRule::Favorite { value: true }]);
        future.version = 99;
        let invalid_sets = [
            SmartCollectionRules::new(MatchMode::All, vec![]),
            SmartCollectionRules::new(MatchMode::Any, vec![]),
            future,
            SmartCollectionRules::new(
                MatchMode::All,
                vec![SmartRule::Year {
                    min: None,
                    max: None,
                }],
            ),
            SmartCollectionRules::new(
                MatchMode::All,
                vec![SmartRule::Rating {
                    min: None,
                    max: None,
                }],
            ),
            SmartCollectionRules::new(
                MatchMode::All,
                vec![SmartRule::Genre {
                    genre: " ".into(),
                    negated: true,
                }],
            ),
            SmartCollectionRules::new(
                MatchMode::All,
                vec![SmartRule::Favorite { value: true }; SMART_RULES_MAX + 1],
            ),
        ];
        for rules in &invalid_sets {
            assert!(rules.validate().is_err(), "{rules:?}");
            assert!(!rules.matches(&cand), "{rules:?}");
            assert!(evaluate_smart_rules(rules, [&cand]).is_empty(), "{rules:?}");
        }

        // Direct single-rule matching fails closed too.
        for rule in [
            SmartRule::Year {
                min: None,
                max: None,
            },
            SmartRule::Rating {
                min: None,
                max: None,
            },
            SmartRule::Genre {
                genre: " ".into(),
                negated: true,
            },
            SmartRule::Kind { kinds: vec![] },
        ] {
            assert!(rule.validate().is_err(), "{rule:?}");
            assert!(!rule.matches(&cand), "{rule:?}");
        }
    }
}
