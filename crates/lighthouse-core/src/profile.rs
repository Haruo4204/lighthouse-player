//! User profiles and their collections.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    media::{
        check_bounded_text, check_optional_text, check_url, MediaId, MAX_DESCRIPTION_CHARS,
        MAX_TITLE_CHARS,
    },
    require_non_empty, ValidationResult,
};

/// Longest accepted profile display name, in chars.
pub const MAX_PROFILE_NAME_CHARS: usize = 128;

/// A local user profile. Favorites, progress, and collections are all
/// scoped to a profile so several people can share one install.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    /// Stable profile identity.
    pub id: Uuid,
    /// Display name.
    pub name: String,
    /// Avatar image URL, if set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
}

impl Profile {
    /// Creates a profile with a fresh random id.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            avatar_url: None,
        }
    }

    /// Validates the bounded/control-free name and avatar URL.
    pub fn validate(&self) -> ValidationResult<()> {
        require_non_empty("name", &self.name)?;
        check_bounded_text("name", &self.name, MAX_PROFILE_NAME_CHARS, false)?;
        if let Some(url) = &self.avatar_url {
            check_url("avatar_url", url)?;
        }
        Ok(())
    }
}

/// A named, ordered list of media items owned by a profile
/// (e.g. "Watchlist", "Comfort films").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Collection {
    /// Stable collection identity.
    pub id: Uuid,
    /// Owning profile.
    pub profile_id: Uuid,
    /// Display name, unique per profile (enforced by the database).
    pub name: String,
    /// Optional longer description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Member items, in display order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub item_ids: Vec<MediaId>,
}

impl Collection {
    /// Creates an empty collection with a fresh random id.
    pub fn new(profile_id: Uuid, name: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            profile_id,
            name: name.into(),
            description: None,
            item_ids: Vec::new(),
        }
    }

    /// Validates the bounded/control-free name and description
    /// and every member id.
    pub fn validate(&self) -> ValidationResult<()> {
        require_non_empty("name", &self.name)?;
        check_bounded_text("name", &self.name, MAX_TITLE_CHARS, false)?;
        check_optional_text(
            "description",
            self.description.as_deref(),
            MAX_DESCRIPTION_CHARS,
            true,
        )?;
        for id in &self.item_ids {
            id.validate()?;
        }
        Ok(())
    }

    /// Appends an item unless already present. Returns `true` if added.
    pub fn add_item(&mut self, id: MediaId) -> bool {
        if self.item_ids.contains(&id) {
            false
        } else {
            self.item_ids.push(id);
            true
        }
    }

    /// Removes an item if present. Returns `true` if removed.
    pub fn remove_item(&mut self, id: &MediaId) -> bool {
        let before = self.item_ids.len();
        self.item_ids.retain(|existing| existing != id);
        self.item_ids.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_validation() {
        assert!(Profile::new("Alex").validate().is_ok());
        assert!(Profile::new("  ").validate().is_err());
        let mut bad_avatar = Profile::new("Alex");
        bad_avatar.avatar_url = Some("not-a-url".to_owned());
        assert!(bad_avatar.validate().is_err());
    }

    #[test]
    fn collection_add_remove_dedupes() {
        let profile = Profile::new("Alex");
        let mut collection = Collection::new(profile.id, "Watchlist");
        let matrix = MediaId::imdb("tt0133093").unwrap();
        assert!(collection.add_item(matrix.clone()));
        assert!(!collection.add_item(matrix.clone()));
        assert_eq!(collection.item_ids.len(), 1);
        assert!(collection.remove_item(&matrix));
        assert!(!collection.remove_item(&matrix));
        assert!(collection.validate().is_ok());
    }

    #[test]
    fn profile_serde_round_trip() {
        let profile = Profile::new("Alex");
        let json = serde_json::to_string(&profile).unwrap();
        let back: Profile = serde_json::from_str(&json).unwrap();
        assert_eq!(back, profile);
    }
}
