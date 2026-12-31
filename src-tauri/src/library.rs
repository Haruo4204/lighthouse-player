use std::collections::{HashMap, HashSet};
use std::sync::MutexGuard;

use lighthouse_core::{
    Collection, MatchMode, MediaId, MediaItem, MediaKind, Profile, SmartCollectionRules, SmartRule,
};
use lighthouse_db::Database;
use serde::Serialize;
use tauri::State;
use ts_rs::TS;
use uuid::Uuid;

use crate::{
    types::{HomeCard, HomeProgress},
    watch::now_secs,
    AppState,
};

#[derive(Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct LibraryCollection {
    pub id: String,
    pub name: String,
    pub smart: bool,
    pub size: usize,
}

#[derive(Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct LibraryStats {
    pub minutes: f64,
    pub movies: u32,
    pub episodes: u32,
    pub titles: u32,
    pub streak: u32,
    pub completion_rate: Option<f64>,
    pub top_genres: Vec<String>,
}

#[derive(Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct LibrarySnapshot {
    pub cards: Vec<HomeCard>,
    pub watched: Vec<String>,
    pub unfinished: Vec<String>,
    pub continue_watching: Vec<HomeProgress>,
    pub history: Vec<LibraryHistoryEntry>,
    pub collections: Vec<LibraryCollection>,
    pub stats: LibraryStats,
}

#[derive(Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct LibraryHistoryEntry {
    pub title: String,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub updated_at: u32,
    pub finished: bool,
}

pub(crate) fn database(state: &AppState) -> Result<MutexGuard<'_, Database>, String> {
    state
        .db
        .as_ref()
        .ok_or("The local database is unavailable")?
        .lock()
        .map_err(|_| "The local database is unavailable".into())
}

pub(crate) fn ensure_profile(db: &Database) -> Result<Profile, String> {
    if let Some(profile) = db
        .list_profiles()
        .map_err(|_| "Could not read profiles")?
        .into_iter()
        .next()
    {
        return Ok(profile);
    }
    let profile = Profile::new("Viewer");
    db.create_profile(&profile, now_secs())
        .map_err(|_| "Could not create a profile")?;
    Ok(profile)
}

pub(crate) fn active_profile(state: &AppState) -> Result<Profile, String> {
    ensure_profile(&*database(state)?)
}

pub(crate) fn saved_ids(state: &AppState) -> Result<HashSet<MediaId>, String> {
    let db = database(state)?;
    let profile = ensure_profile(&db)?;
    Ok(db
        .list_favorites(profile.id)
        .map_err(|_| "Could not read saved titles")?
        .into_iter()
        .map(|item| item.id)
        .collect())
}

#[tauri::command]
pub fn library_snapshot(state: State<'_, AppState>) -> Result<LibrarySnapshot, String> {
    let db = database(&state)?;
    let profile = ensure_profile(&db)?.id;
    let favorites = db
        .list_favorites(profile)
        .map_err(|_| "Could not read saved titles")?;
    let saved = favorites
        .iter()
        .map(|item| item.id.clone())
        .collect::<HashSet<_>>();
    let mut all = favorites;
    let mut watched = HashSet::new();
    let mut unfinished = HashSet::new();
    let mut history = Vec::new();
    let mut cursor = None;
    for _ in 0..10 {
        let page = db
            .list_playback_progress_page(profile, 200, cursor.as_ref())
            .map_err(|_| "Could not read watch progress")?;
        for record in page.entries {
            if history.len() < 100
                && (record.progress.is_finished() || record.progress.is_in_progress())
            {
                let (season, episode) = record.episode.unzip();
                history.push(LibraryHistoryEntry {
                    title: lighthouse_addon::redact_text(&record.media.title),
                    season,
                    episode,
                    updated_at: u32::try_from(record.updated_at).unwrap_or_default(),
                    finished: record.progress.is_finished(),
                });
            }
            if record.progress.is_finished() {
                watched.insert(record.media.id.clone());
            } else if record.progress.is_in_progress() {
                unfinished.insert(record.media.id.clone());
            }
            all.push(record.media);
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    let mut collections = Vec::new();
    for collection in db
        .list_collections(profile)
        .map_err(|_| "Could not read collections")?
    {
        let items = db
            .list_collection_items(collection.id)
            .map_err(|_| "Could not read collection titles")?;
        collections.push(LibraryCollection {
            id: collection.id.to_string(),
            name: collection.name,
            smart: false,
            size: items.len(),
        });
        all.extend(items);
    }
    for collection in db
        .list_smart_collections(profile)
        .map_err(|_| "Could not read smart collections")?
    {
        let size = db
            .evaluate_smart_collection(collection.id)
            .map_err(|_| "Could not evaluate a smart collection")?
            .map_or(0, |items| items.len());
        collections.push(LibraryCollection {
            id: collection.id.to_string(),
            name: collection.name,
            smart: true,
            size,
        });
    }
    let progress = db
        .continue_watching(profile, 24)
        .map_err(|_| "Could not read Continue watching")?;
    let stats = db
        .statistics(profile, now_secs())
        .map_err(|_| "Could not read viewing statistics")?;
    drop(db);
    let unique = all
        .into_iter()
        .filter(|item| matches!(item.kind, MediaKind::Movie | MediaKind::Series))
        .map(|item| (item.id.clone(), item))
        .collect::<HashMap<_, _>>();
    let mut unique = unique.into_iter().collect::<Vec<_>>();
    unique.sort_by(|(_, a), (_, b)| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then_with(|| a.id.to_string().cmp(&b.id.to_string()))
    });
    let ids = unique
        .iter()
        .take(2_000)
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    let cards = state
        .home
        .register_cards(unique.into_iter().map(|(_, item)| (item, None)), &saved)?;
    let matching = |set: &HashSet<MediaId>| {
        cards
            .iter()
            .zip(&ids)
            .filter(|(_, id)| set.contains(id))
            .map(|(card, _)| card.id.clone())
            .collect()
    };
    let watched = matching(&watched);
    let unfinished = matching(&unfinished);
    Ok(LibrarySnapshot {
        cards,
        watched,
        unfinished,
        collections,
        continue_watching: state.home.register_progress(progress, &saved)?,
        history,
        stats: LibraryStats {
            minutes: stats.estimated_watched_secs / 60.0,
            movies: stats.movies_finished.min(u32::MAX.into()) as u32,
            episodes: stats.episodes_finished.min(u32::MAX.into()) as u32,
            titles: stats.titles_finished.min(u32::MAX.into()) as u32,
            streak: stats.current_streak_days.min(u32::MAX.into()) as u32,
            completion_rate: stats.completion_rate,
            top_genres: stats
                .top_genres
                .into_iter()
                .map(|genre| format!("{} ({})", genre.genre, genre.titles))
                .collect(),
        },
    })
}

fn collection_items(db: &Database, profile: Uuid, id: Uuid) -> Result<Vec<MediaItem>, String> {
    if db
        .get_collection(id)
        .map_err(|_| "Could not read the collection")?
        .is_some_and(|entry| entry.profile_id == profile)
    {
        return db
            .list_collection_items(id)
            .map_err(|_| "Could not read collection titles".into());
    }
    if db
        .get_smart_collection(id)
        .map_err(|_| "Could not read the smart collection")?
        .is_some_and(|entry| entry.profile_id == profile)
    {
        return db
            .evaluate_smart_collection(id)
            .map_err(|_| "Could not evaluate the smart collection".into())
            .map(Option::unwrap_or_default);
    }
    Err("Collection unavailable".into())
}

#[tauri::command]
pub fn library_collection(id: Uuid, state: State<'_, AppState>) -> Result<Vec<HomeCard>, String> {
    let db = database(&state)?;
    let profile = ensure_profile(&db)?.id;
    let items = collection_items(&db, profile, id)?;
    drop(db);
    state.home.register_cards(
        items.into_iter().map(|item| (item, None)),
        &saved_ids(&state)?,
    )
}

#[tauri::command]
pub fn library_create_collection(
    name: String,
    genre: Option<String>,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let db = database(&state)?;
    let profile = ensure_profile(&db)?.id;
    let name = name.trim();
    if db
        .list_collections(profile)
        .map_err(|_| "Could not read collections")?
        .iter()
        .any(|entry| entry.name.eq_ignore_ascii_case(name))
        || db
            .list_smart_collections(profile)
            .map_err(|_| "Could not read collections")?
            .iter()
            .any(|entry| entry.name.eq_ignore_ascii_case(name))
    {
        return Err("A collection already has this name".into());
    }
    if let Some(genre) = genre {
        let rules = SmartCollectionRules::new(
            MatchMode::All,
            vec![SmartRule::Genre {
                genre: genre.trim().into(),
                negated: false,
            }],
        );
        let collection = db
            .create_smart_collection(profile, name, &rules, now_secs())
            .map_err(|err| err.to_string())?;
        return Ok(collection.id.to_string());
    }
    let collection = Collection::new(profile, name);
    db.create_collection(&collection, now_secs())
        .map_err(|err| err.to_string())?;
    Ok(collection.id.to_string())
}

#[tauri::command]
pub fn library_edit_collection(
    id: Uuid,
    name: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let db = database(&state)?;
    let profile = ensure_profile(&db)?.id;
    if let Some(mut collection) = db
        .get_collection(id)
        .map_err(|_| "Could not read the collection")?
        .filter(|entry| entry.profile_id == profile)
    {
        if let Some(name) = name {
            let name = name.trim();
            if db
                .list_collections(profile)
                .map_err(|_| "Could not read collections")?
                .iter()
                .any(|entry| entry.id != id && entry.name.eq_ignore_ascii_case(name))
                || db
                    .list_smart_collections(profile)
                    .map_err(|_| "Could not read collections")?
                    .iter()
                    .any(|entry| entry.name.eq_ignore_ascii_case(name))
            {
                return Err("A collection already has this name".into());
            }
            collection.name = name.into();
            db.update_collection(&collection, now_secs())
                .map_err(|err| err.to_string())?;
        } else {
            db.delete_collection(id)
                .map_err(|_| "Could not delete the collection")?;
        }
        return Ok(());
    }
    let smart = db
        .get_smart_collection(id)
        .map_err(|_| "Could not read the smart collection")?
        .filter(|entry| entry.profile_id == profile)
        .ok_or("Collection unavailable")?;
    if let Some(name) = name {
        db.update_smart_collection(smart.id, name.trim(), &smart.rules, now_secs())
            .map_err(|err| err.to_string())?;
    } else {
        db.delete_smart_collection(id)
            .map_err(|_| "Could not delete the smart collection")?;
    }
    Ok(())
}

#[tauri::command]
pub fn library_mark_watched(
    card: Uuid,
    season: Option<u32>,
    episode: Option<u32>,
    watched: bool,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let item = state.home.watch_item(card)?;
    let episode = match (item.kind, season, episode) {
        (MediaKind::Movie, None, None) => None,
        (MediaKind::Series, Some(season), Some(episode)) => Some((season, episode)),
        _ => return Err("Choose a movie or an episode".into()),
    };
    let db = database(&state)?;
    let profile = ensure_profile(&db)?.id;
    if watched {
        db.upsert_media_item(&item, now_secs())
            .map_err(|_| "Could not save the title")?;
        db.mark_watched(profile, &item.id, episode, None, now_secs())
    } else {
        db.mark_unwatched(profile, &item.id, episode)
    }
    .map_err(|_| "Could not update watch history")?;
    Ok(())
}

#[tauri::command]
pub fn library_collection_member(
    collection: Uuid,
    card: Uuid,
    add: bool,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let item = state.home.watch_item(card)?;
    let db = database(&state)?;
    let profile = ensure_profile(&db)?.id;
    if !db
        .get_collection(collection)
        .map_err(|_| "Could not read collections")?
        .is_some_and(|entry| entry.profile_id == profile)
    {
        return Err("Collection unavailable".into());
    }
    if add {
        db.upsert_media_item(&item, now_secs())
            .map_err(|_| "Could not save the title")?;
        db.add_collection_item(collection, &item.id, now_secs())
            .map_err(|_| "Could not add the title to the collection")?;
    } else {
        db.remove_collection_item(collection, &item.id)
            .map_err(|_| "Could not remove the title from the collection")?;
    }
    Ok(())
}

#[tauri::command]
pub fn library_dismiss(
    card: Uuid,
    season: Option<u32>,
    episode: Option<u32>,
    undo: bool,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if season.is_some() != episode.is_some() {
        return Err("Invalid episode".into());
    }
    let item = state.home.watch_item(card)?;
    let episode = season.zip(episode);
    let db = database(&state)?;
    let profile = ensure_profile(&db)?.id;
    if undo {
        db.undismiss_continue_watching(profile, &item.id, episode)
            .map_err(|_| "Could not restore the title")?;
    } else {
        let entry = db
            .get_playback_progress(profile, &item.id, episode)
            .map_err(|_| "Could not read progress")?
            .ok_or("No saved progress")?;
        db.dismiss_continue_watching(
            profile,
            &item.id,
            episode,
            entry.progress.position_secs,
            now_secs(),
        )
        .map_err(|_| "Could not dismiss the title")?;
    }
    Ok(())
}

#[tauri::command]
pub fn library_clear_history(state: State<'_, AppState>) -> Result<(), String> {
    let db = database(&state)?;
    let profile = ensure_profile(&db)?.id;
    db.clear_history(profile)
        .map_err(|_| "Could not clear viewing history")?;
    Ok(())
}
