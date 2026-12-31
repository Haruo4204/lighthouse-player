use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use lighthouse_core::MediaKind;
use lighthouse_metadata::{
    search_result_tiles, CatalogEntry, CatalogKey, CatalogQuery, CatalogRow, MetadataService,
};
use serde::{Deserialize, Serialize};
use tauri::State;
use ts_rs::TS;
use uuid::Uuid;

use crate::{library, types::HomeCard, watch::now_secs, AppState};

const RECENT_KEY: &str = "recent_searches";
const MAX_ROUTES: usize = 128;

#[derive(Default)]
pub struct BrowseCursors(Mutex<VecDeque<(Uuid, Vec<CatalogQuery>)>>);

#[derive(Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct BrowsePage {
    pub cards: Vec<HomeCard>,
    pub genres: Vec<String>,
    pub next: Option<String>,
    pub partial: bool,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BrowseKind {
    Movies,
    Series,
    Anime,
}

fn service(state: &AppState) -> Result<&MetadataService, String> {
    state
        .home
        .metadata()
        .ok_or("Catalog service is unavailable".into())
}

/// Enough titles to fill a large window, and how long to hold the page for
/// more once there are that many.
const FULL_SCREEN: usize = 24;
const GATHER: Duration = Duration::from_millis(700);
/// How long a following page may wait. Whoever is slower than this is left
/// out; its answer is saved when it comes and shows at the next visit.
const FOLLOWING: Duration = Duration::from_millis(3_000);
const LOOK_AGAIN: Duration = Duration::from_millis(120);

fn wanted(kind: Option<BrowseKind>, entry: &CatalogEntry) -> bool {
    let anime = crate::home::is_anime(&entry.item, Some(entry));
    matches!(entry.item.kind, MediaKind::Movie | MediaKind::Series)
        && match kind {
            Some(BrowseKind::Movies) => !anime && entry.item.kind == MediaKind::Movie,
            Some(BrowseKind::Series) => !anime && entry.item.kind == MediaKind::Series,
            Some(BrowseKind::Anime) => anime,
            None => true,
        }
}

/// One query's rows. `late` are catalogs that have not answered yet.
struct Answer {
    rows: Vec<CatalogRow>,
    late: Vec<CatalogQuery>,
}

async fn saved_answer(metadata: &MetadataService, query: &CatalogQuery) -> Option<Answer> {
    let saved = metadata.catalogs_cached(query).await.ok()?;
    let waiting: HashSet<usize> = saved.pending_rows.into_iter().collect();
    let mut answer = Answer {
        rows: Vec::new(),
        late: Vec::new(),
    };
    for (index, row) in saved.report.page.rows.into_iter().enumerate() {
        // A saved copy past its freshness still counts: it is shown now and
        // replaced in the background.
        if waiting.contains(&index) && row.error.is_some() {
            let key = CatalogKey::of_row(&row);
            answer.late.push(query.clone().only_catalog(key));
        } else {
            answer.rows.push(row);
        }
    }
    Some(answer)
}

/// Ask every catalog, but never let the slowest one hold the page. Saved
/// titles come back at once. Otherwise this waits only until there is a
/// screen full; late catalogs keep loading and join a following page.
async fn gather(
    metadata: &MetadataService,
    queries: &[CatalogQuery],
    kind: Option<BrowseKind>,
) -> Vec<Option<Answer>> {
    let mut answers: Vec<Option<Answer>> = Vec::new();
    for query in queries {
        answers.push(saved_answer(metadata, query).await);
    }
    let count = |answers: &[Option<Answer>]| {
        answers
            .iter()
            .flatten()
            .flat_map(|answer| &answer.rows)
            .flat_map(|row| &row.entries)
            .filter(|entry| wanted(kind, entry))
            .count()
    };
    let mut requests = tokio::task::JoinSet::new();
    for (index, query) in queries.iter().enumerate() {
        let (metadata, query) = (metadata.clone(), query.clone());
        requests.spawn(async move { (index, metadata.catalogs_report(&query).await.ok()) });
    }
    let started = Instant::now();
    let mut complete = vec![false; queries.len()];
    let all_saved = answers
        .iter()
        .all(|answer| answer.as_ref().is_some_and(|answer| answer.late.is_empty()));
    if !all_saved && count(&answers) < FULL_SCREEN {
        loop {
            match tokio::time::timeout(LOOK_AGAIN, requests.join_next()).await {
                Ok(None) => break,
                Ok(Some(Ok((index, report)))) => {
                    complete[index] = true;
                    answers[index] = report.map(|report| Answer {
                        rows: report.page.rows,
                        late: Vec::new(),
                    });
                    continue;
                }
                Ok(Some(Err(_))) => continue,
                Err(_) if started.elapsed() < GATHER => continue,
                Err(_) => {}
            }
            for (index, query) in queries.iter().enumerate() {
                if !complete[index] {
                    answers[index] = saved_answer(metadata, query).await;
                }
            }
            if count(&answers) >= FULL_SCREEN
                || (queries.iter().all(|query| query.only.is_some())
                    && started.elapsed() >= FOLLOWING)
            {
                break;
            }
        }
    }
    requests.detach_all();
    answers
}

async fn fetch_page(
    state: &AppState,
    queries: Vec<CatalogQuery>,
    kind: Option<BrowseKind>,
    upcoming: bool,
) -> Result<BrowsePage, String> {
    let answers = gather(service(state)?, &queries, kind).await;
    let mut pending = Vec::new();
    let mut late = Vec::new();
    let mut entries = Vec::new();
    let mut genres = HashSet::new();
    let mut partial = false;
    for (query, answer) in queries.iter().zip(answers) {
        let Some(answer) = answer else {
            partial = true;
            continue;
        };
        state.home.note_ranks(&answer.rows);
        // One missing chart is not worth a warning while its provider still
        // fills the page. A silent provider or a broken next page is.
        let answered: HashSet<&str> = answer
            .rows
            .iter()
            .filter(|row| row.error.is_none())
            .map(|row| row.addon_id.as_str())
            .collect();
        partial |= answer.rows.iter().any(|row| {
            row.error.is_some()
                && (query.skip > 0
                    || (query.only.is_none() && !answered.contains(row.addon_id.as_str())))
        });
        // A catalog that was already given a second chance does not hold up
        // the next page as well.
        if query.only.is_none() {
            late.extend(answer.late);
        }
        for row in answer.rows {
            // An anime catalog has nothing for Movies on its later pages
            // either, so it is not asked for them.
            let useful = row.entries.iter().any(|entry| wanted(kind, entry));
            if !useful && !row.entries.is_empty() {
                continue;
            }
            if let Some(next) = query.next_page(&row).filter(|query| query.skip <= 10_000) {
                pending.push(next);
            }
            for entry in row.entries {
                if wanted(kind, &entry) {
                    genres.extend(crate::genres::normalize(&entry.item.genres));
                    entries.push((entry.item.clone(), Some(entry)));
                }
            }
        }
    }
    late.append(&mut pending);
    let mut pending = late;
    let saved = library::saved_ids(state)?;
    let mut cards = state.home.register_cards(entries, &saved)?;
    if upcoming {
        state.home.mark_upcoming(&mut cards);
    }
    let next = if pending.is_empty() {
        None
    } else {
        let id = Uuid::new_v4();
        let mut cursors = state
            .browse
            .0
            .lock()
            .map_err(|_| "Catalog state is unavailable")?;
        pending.truncate(32);
        cursors.push_back((id, pending));
        if cursors.len() > MAX_ROUTES {
            cursors.pop_front();
        }
        Some(id.to_string())
    };
    let mut genres: Vec<_> = genres.into_iter().collect();
    genres.sort_unstable();
    Ok(BrowsePage {
        cards,
        genres,
        next,
        partial,
    })
}

fn cursor_queries(state: &AppState, cursor: Uuid) -> Result<Vec<CatalogQuery>, String> {
    state
        .browse
        .0
        .lock()
        .map_err(|_| "Catalog state is unavailable")?
        .iter()
        .find(|(id, _)| *id == cursor)
        .map(|(_, queries)| queries.clone())
        .ok_or_else(|| "This catalog page expired. Refresh to start again.".into())
}

#[tauri::command]
pub async fn browse_page(
    kind: BrowseKind,
    cursor: Option<Uuid>,
    retry: Option<bool>,
    state: State<'_, AppState>,
) -> Result<BrowsePage, String> {
    if retry == Some(true) {
        service(&state)?.retry_failed_catalogs();
    }
    let queries = if let Some(cursor) = cursor {
        cursor_queries(&state, cursor)?
    } else {
        let mut query = CatalogQuery::browse();
        query.kind = match kind {
            BrowseKind::Movies => Some(MediaKind::Movie),
            BrowseKind::Series => Some(MediaKind::Series),
            BrowseKind::Anime => None,
        };
        if matches!(kind, BrowseKind::Anime) {
            vec![
                CatalogQuery {
                    kind: Some(MediaKind::Series),
                    ..query.clone()
                },
                CatalogQuery {
                    kind: Some(MediaKind::Movie),
                    ..query
                },
            ]
        } else {
            vec![query]
        }
    };
    fetch_page(&state, queries, Some(kind), false).await
}

#[tauri::command]
pub async fn home_shelf_page(
    shelf: String,
    cursor: Option<Uuid>,
    state: State<'_, AppState>,
) -> Result<BrowsePage, String> {
    let queries = if let Some(cursor) = cursor {
        cursor_queries(&state, cursor)?
    } else {
        state.home.shelf_queries(&shelf)?
    };
    fetch_page(&state, queries, None, shelf == "upcoming").await
}

#[tauri::command]
pub async fn search_titles(
    query: String,
    // Answer from saved catalogs alone, at once.
    saved: Option<bool>,
    state: State<'_, AppState>,
) -> Result<BrowsePage, String> {
    let query = normalized(&query)?;
    let profile = library::active_profile(&state)?;
    let metadata = service(&state)?;
    let error = "Could not search the catalogs";
    let known = metadata
        .search_saved(&profile, &query)
        .await
        .map_err(|_| error)?;
    let (results, known) = if saved == Some(true) {
        (known, None)
    } else {
        let results = metadata
            .search_with_library(&profile, &query, None)
            .await
            .map_err(|_| error)?;
        (results, Some(known))
    };
    let partial = !results.failures.is_empty();
    let items = search_result_tiles(&results)
        .into_iter()
        // A saved title stays in the list when its own catalog cannot search.
        .chain(known.iter().flat_map(search_result_tiles))
        .map(|entry| (entry.item, entry.details_entry));
    Ok(BrowsePage {
        cards: state
            .home
            .register_cards(items, &library::saved_ids(&state)?)?,
        genres: Vec::new(),
        next: None,
        partial,
    })
}

/// Somebody's films and shows.
#[derive(Serialize, TS)]
#[ts(export, export_to = "../../ui/src/types/generated/")]
#[serde(rename_all = "camelCase")]
pub struct PersonPage {
    pub name: String,
    pub about: Option<String>,
    pub cards: Vec<HomeCard>,
}

/// Where the poster of a title that no catalog has shown yet comes from.
fn poster(imdb: &str) -> String {
    if crate::extensions::PUBLIC_RELEASE {
        // The free key that RatingPosterDB publishes for everyone.
        format!("https://api.ratingposterdb.com/t0-free-rpdb/imdb/poster-default/{imdb}.jpg")
    } else {
        format!("https://images.metahub.space/poster/medium/{imdb}/img")
    }
}

/// The person called `name`: credited on `title`, or else searched for.
#[tauri::command]
pub async fn person_titles(
    name: String,
    title: Option<Uuid>,
    state: State<'_, AppState>,
) -> Result<Option<PersonPage>, String> {
    let name = normalized(&name)?;
    let metadata = service(&state)?;
    let credited = title
        .and_then(|id| state.home.watch_item(id).ok())
        .and_then(|item| state.home.known_imdb_id(&item));
    let Some(person) = metadata
        .person(&name, credited.as_deref(), title.is_none())
        .await
        .map_err(|_| "Could not look up this person")?
    else {
        return Ok(None);
    };
    let known = metadata
        .catalogs_cached(&CatalogQuery::browse())
        .await
        .map(|page| page.report.page.rows)
        .unwrap_or_default();
    // A title that a catalog has shown keeps the picture and text it has there.
    let known: std::collections::HashMap<_, _> = known
        .iter()
        .flat_map(|row| &row.entries)
        .map(|entry| (&entry.item.id.external_id, entry))
        .collect();
    let items = person
        .titles
        .into_iter()
        .map(|mut item| match known.get(&item.id.external_id) {
            Some(entry) => (entry.item.clone(), Some((*entry).clone())),
            None => {
                item.poster_url = Some(poster(&item.id.external_id));
                (item, None)
            }
        });
    Ok(Some(PersonPage {
        name: person.name,
        about: person.about,
        cards: state
            .home
            .register_cards(items, &library::saved_ids(&state)?)?,
    }))
}

fn normalized(query: &str) -> Result<String, String> {
    let query = query.trim();
    if query.is_empty() || query.chars().count() > 120 || query.chars().any(char::is_control) {
        return Err("Enter a title of up to 120 characters".into());
    }
    Ok(query.to_owned())
}

fn recents(db: &lighthouse_db::Database) -> Result<Vec<String>, String> {
    let saved = db
        .get_app_setting(RECENT_KEY)
        .map_err(|_| "Could not read recent searches")?;
    Ok(saved
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default())
}

#[tauri::command]
pub fn recent_searches(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    recents(&*library::database(&state)?)
}

#[tauri::command]
pub fn record_search(query: String, state: State<'_, AppState>) -> Result<Vec<String>, String> {
    let query = normalized(&query)?;
    let db = library::database(&state)?;
    let mut recent = recents(&db)?;
    let key = query.to_lowercase();
    recent.retain(|entry| entry.to_lowercase() != key);
    recent.insert(0, query);
    recent.truncate(12);
    db.set_app_setting(RECENT_KEY, &serde_json::json!(recent), now_secs())
        .map_err(|_| "Could not save recent searches")?;
    Ok(recent)
}

#[tauri::command]
pub fn clear_recent_searches(state: State<'_, AppState>) -> Result<(), String> {
    library::database(&state)?
        .delete_app_setting(RECENT_KEY)
        .map_err(|_| "Could not clear recent searches")?;
    Ok(())
}
