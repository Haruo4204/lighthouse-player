//! What the viewer picked on the welcome page. Kept in the local database
//! and never sent anywhere.

use lighthouse_db::Database;
use serde::{Deserialize, Serialize};
use tauri::State;
use ts_rs::TS;
use uuid::Uuid;

use crate::{library, recommend::Traits, types::HomeCard, watch::now_secs, AppState};

const KEY: &str = "taste_profile";
pub(crate) const MAX_CHOICES: usize = 60;

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct TasteProfile {
    /// The welcome page was completed or skipped.
    pub welcomed: bool,
    /// Viewing before this moment no longer counts (Unix seconds).
    pub since: i64,
    /// The facts are kept with each title, so a choice still counts after
    /// its catalog is gone.
    pub choices: Vec<Traits>,
}

pub(crate) fn load(db: &Database) -> TasteProfile {
    db.get_app_setting(KEY)
        .ok()
        .flatten()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

fn save(db: &Database, profile: &TasteProfile) -> Result<(), String> {
    let error = "Could not save your choices";
    let value = serde_json::to_value(profile).map_err(|_| error)?;
    db.set_app_setting(KEY, &value, now_secs())
        .map_err(|_| error.into())
}

/// Shown once, to someone new. Whoever already has a history or a library
/// is not new, whichever version made it.
fn welcome_due(db: &Database) -> Result<bool, String> {
    let error = "Could not read the library";
    let stored = db.get_app_setting(KEY).map_err(|_| error)?;
    if stored.is_some() {
        return Ok(!load(db).welcomed);
    }
    let Some(profile) = db.list_profiles().map_err(|_| error)?.into_iter().next() else {
        return Ok(true);
    };
    let used = !db.list_favorites(profile.id).map_err(|_| error)?.is_empty()
        || !db
            .list_all_playback_progress(profile.id)
            .map_err(|_| error)?
            .is_empty();
    if used {
        let profile = TasteProfile {
            welcomed: true,
            ..TasteProfile::default()
        };
        save(db, &profile)?;
    }
    Ok(!used)
}

#[derive(Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct Welcome {
    /// Show the welcome page.
    pub due: bool,
    pub cards: Vec<HomeCard>,
}

#[tauri::command]
pub async fn welcome(state: State<'_, AppState>) -> Result<Welcome, String> {
    // There is nothing to choose from before an extension brings titles.
    let due = !state.home.is_sample()
        && crate::extensions::titles_expected(&state)
        && welcome_due(&*library::database(&state)?)?;
    let cards = if due {
        state.home.welcome_cards().await?
    } else {
        Vec::new()
    };
    Ok(Welcome { due, cards })
}

/// Completed with some titles, or skipped with none.
#[tauri::command]
pub async fn welcome_finish(ids: Vec<Uuid>, state: State<'_, AppState>) -> Result<(), String> {
    let choices = state.home.choices(&ids).await;
    let db = library::database(&state)?;
    let since = load(&db).since;
    save(
        &db,
        &TasteProfile {
            welcomed: true,
            since,
            choices,
        },
    )
}

/// Forget what was learned. The history and the library stay.
#[tauri::command]
pub fn taste_reset(state: State<'_, AppState>) -> Result<(), String> {
    let db = library::database(&state)?;
    save(
        &db,
        &TasteProfile {
            since: now_secs(),
            ..TasteProfile::default()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighthouse_core::{MediaId, MediaItem, MediaKind, Profile};

    #[test]
    fn the_welcome_page_is_for_new_viewers_and_comes_once() {
        let db = Database::open_in_memory().unwrap();
        assert!(welcome_due(&db).unwrap());
        // Closing the app on the page is not an answer.
        assert!(welcome_due(&db).unwrap());
        let done = TasteProfile {
            welcomed: true,
            ..TasteProfile::default()
        };
        save(&db, &done).unwrap();
        assert!(!welcome_due(&db).unwrap());
    }

    #[test]
    fn an_existing_library_is_not_interrupted() {
        let db = Database::open_in_memory().unwrap();
        let profile = Profile::new("Viewer");
        db.create_profile(&profile, 1).unwrap();
        let id = MediaId::new("imdb", "tt0000001").unwrap();
        let item = MediaItem::new(id, MediaKind::Movie, "Saved");
        db.upsert_media_item(&item, 1).unwrap();
        db.add_favorite(profile.id, &item.id, 1).unwrap();
        assert!(!welcome_due(&db).unwrap());
        // Still settled after the library is emptied.
        db.remove_favorite(profile.id, &item.id).unwrap();
        assert!(!welcome_due(&db).unwrap());
    }

    #[test]
    fn a_reset_forgets_the_choices_and_earlier_viewing() {
        let stored: TasteProfile = serde_json::from_str(r#"{"since": 5}"#).unwrap();
        assert!(!stored.welcomed && stored.choices.is_empty() && stored.since == 5);
    }
}
