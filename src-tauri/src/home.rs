use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use chrono::Datelike;
use lighthouse_core::{MediaId, MediaItem, MediaKind, WatchProgress};
use lighthouse_db::Database;
use lighthouse_metadata::{
    is_imdb_id, known, merge_richer_detailed_details, CatalogEntry, CatalogPage, CatalogQuery,
    CatalogRow, DetailResult, DetailedDetailResult, ImageCache, MetadataService,
    MetadataServiceConfig, TitleTraits,
};
use serde::{Deserialize, Serialize};
use tauri::http::{Response, StatusCode};
use tauri::Emitter;
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::recommend::{self, Signal, Traits};
use crate::types::{HomeArrangement, HomeCard, HomeProgress, HomeShelf, HomeSnapshot};
use crate::AppState;

const MAX_CARDS: usize = 24;
const MAX_SHELVES: usize = 16;
const BLENDED_ROW: usize = 60;
/// How many titles take turns at the top of Home. More than the page shows, so
/// one without a usable picture can be left out.
const FEATURED: usize = 8;
const WELCOME_TITLES: usize = 56;
const SHOWN_KEY: &str = "recommendations_shown";
const FIXTURE_PATH: &str = "../assets/fixtures";

#[derive(Clone)]
enum Artwork {
    Remote(String),
    Fixture(PathBuf),
}

#[derive(Clone)]
struct Source {
    item: Option<MediaItem>,
    catalog: Option<CatalogEntry>,
    poster: Option<Artwork>,
    backdrop: Option<Artwork>,
    upcoming: bool,
}

#[derive(Default)]
struct Registry {
    ids: HashMap<String, Uuid>,
    sources: HashMap<Uuid, Source>,
    order: VecDeque<(String, Uuid)>,
    details_art: HashMap<Uuid, HashMap<String, Artwork>>,
    shelf_queries: HashMap<String, Vec<CatalogQuery>>,
    ranks: HashMap<MediaId, Rank>,
    knowledge: Arc<Knowledge>,
}

#[derive(Clone, Copy)]
struct Rank {
    /// Best position in any catalog; 0 is the top.
    place: u32,
    /// Position in a chart of what is popular, or trending.
    popular: Option<u32>,
    trending: Option<u32>,
}

/// Background facts that enrich cards once they are available.
#[derive(Default)]
struct Knowledge {
    traits: HashMap<String, TitleTraits>,
    scores: HashMap<MediaId, f32>,
}

/// Which recommendations were on Home, so ignored ones can step back.
#[derive(Default, Serialize, Deserialize)]
struct Shown {
    day: u32,
    ids: Vec<String>,
    counts: recommend::Fatigue,
}

impl Registry {
    fn note_ranks<'a>(&mut self, rows: impl Iterator<Item = &'a CatalogRow>) {
        for row in rows {
            let id = row.catalog_id.as_str();
            // Kitsu's own trending list is its all-time favorites again; what
            // people watch now is the season that is on air.
            let trend = match id.strip_prefix("kitsu-anime-") {
                Some(list) => list == "airing",
                None => id.contains("trending"),
            };
            let popular = !id.contains("rated") && (id.contains("popular") || id.contains("top"));
            for (index, entry) in row.entries.iter().enumerate() {
                let place = row.skip.saturating_add(index as u32);
                let better = |old: Option<u32>, here: bool| match old {
                    Some(old) if here => Some(old.min(place)),
                    None if here => Some(place),
                    old => old,
                };
                let rank = self.ranks.entry(entry.item.id.clone()).or_insert(Rank {
                    place,
                    popular: None,
                    trending: None,
                });
                rank.place = rank.place.min(place);
                rank.popular = better(rank.popular, popular);
                rank.trending = better(rank.trending, trend);
            }
        }
        if self.ranks.len() > 20_000 {
            self.ranks.clear();
        }
    }

    fn register(&mut self, previous: &Self, identity: String, source: Source) -> String {
        let id = *self.ids.entry(identity.clone()).or_insert_with(|| {
            previous
                .ids
                .get(&identity)
                .copied()
                .unwrap_or_else(Uuid::new_v4)
        });
        self.sources.insert(id, source);
        id.to_string()
    }

    fn merge(&mut self, next: Self) {
        for (identity, id) in next.ids {
            if !self.ids.contains_key(&identity) {
                self.order.push_back((identity.clone(), id));
            }
            self.ids.insert(identity, id);
        }
        for (id, mut source) in next.sources {
            if source.catalog.is_none() {
                if let Some(old) = self.sources.get(&id) {
                    source.catalog = old.catalog.clone();
                    source.upcoming = old.upcoming;
                }
            }
            self.sources.insert(id, source);
        }
        while self.order.len() > 8_192 {
            if let Some((identity, id)) = self.order.pop_front() {
                self.ids.remove(&identity);
                self.sources.remove(&id);
                self.details_art.remove(&id);
            }
        }
    }
}

/// A title's details plus the identifiers playback needs.
#[derive(Default)]
pub(crate) struct TitleRecord {
    pub detail: Option<DetailedDetailResult>,
    pub imdb_id: Option<String>,
    pub trailer: Option<String>,
    pub age_rating: Option<String>,
}

const RECORD_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// Long enough for everyone who is asking right now, short enough that
/// "Try again" really tries.
const INCOMPLETE_TTL: Duration = Duration::from_secs(8);
const RECORDS: usize = 512;

/// Several aired episodes without a picture of their own.
fn lacks_stills(detail: &DetailResult) -> bool {
    let episodes = &detail.details.episodes;
    let bare = episodes
        .iter()
        .filter(|episode| episode.thumbnail_url.is_none())
        .count();
    bare > 0 && bare * 3 >= episodes.len()
}

/// Pictures from the episode guide where the provider has none.
async fn with_stills<E>(
    mut detail: DetailResult,
    guide: impl std::future::Future<Output = Result<DetailResult, E>>,
) -> DetailResult {
    let Ok(Ok(guide)) = tokio::time::timeout(Duration::from_millis(1_200), guide).await else {
        return detail;
    };
    let stills: HashMap<_, _> = guide
        .details
        .episodes
        .into_iter()
        .filter_map(|episode| {
            Some((
                (episode.season_number, episode.episode_number),
                episode.thumbnail_url?,
            ))
        })
        .collect();
    for episode in &mut detail.details.episodes {
        if episode.thumbnail_url.is_none() {
            episode.thumbnail_url = stills
                .get(&(episode.season_number, episode.episode_number))
                .cloned();
        }
    }
    detail
}

/// Prefer the extension's answer, but never make a viewer wait on a slow
/// one: the guide starts after `head_start` and wins `grace` later.
async fn first_with_episodes(
    provider: impl Future<Output = Option<DetailResult>>,
    guide: impl Future<Output = Option<DetailResult>>,
    head_start: Duration,
    grace: Duration,
) -> Option<DetailResult> {
    let usable = |detail: &DetailResult| !detail.details.episodes.is_empty();
    tokio::pin!(provider, guide);
    if let Ok(answer) = tokio::time::timeout(head_start, &mut provider).await {
        return match answer.filter(usable) {
            Some(detail) => Some(detail),
            None => guide.await,
        };
    }
    tokio::select! {
        answer = &mut provider => match answer.filter(usable) {
            Some(detail) => Some(detail),
            None => guide.await,
        },
        answer = &mut guide => match answer.filter(usable) {
            Some(guide) => tokio::time::timeout(grace, provider)
                .await
                .ok()
                .flatten()
                .filter(usable)
                .or(Some(guide)),
            None => tokio::time::timeout(Duration::from_secs(12), provider)
                .await
                .ok()
                .flatten(),
        },
    }
}

/// A few catalogs that never answer must not use up every slot, and must not
/// be asked again on every visit.
fn tuning() -> MetadataServiceConfig {
    MetadataServiceConfig {
        max_concurrency: 24,
        catalog_timeout: Duration::from_secs(12),
        failure_backoff: Duration::from_secs(10 * 60),
        // Play starts with the first good answer, so a slow provider may
        // take its time without anyone waiting for it.
        stream_timeout: Duration::from_secs(10),
        ..MetadataServiceConfig::default()
    }
}

type Records = HashMap<MediaId, (Instant, Arc<TitleRecord>)>;

pub struct HomeService {
    records: Mutex<Records>,
    lookups: Mutex<HashMap<MediaId, Arc<tokio::sync::Mutex<()>>>>,
    db: Option<Arc<Mutex<Database>>>,
    metadata: Option<MetadataService>,
    images: Option<ImageCache>,
    registry: Mutex<Registry>,
    variants: Option<PathBuf>,
    decode_slots: Semaphore,
    /// Titles made ready in advance, and whether the full picture was too.
    prepared: Mutex<HashMap<Uuid, bool>>,
    prepare_slots: Semaphore,
    prepare_round: std::sync::atomic::AtomicU64,
    sample: bool,
    sample_saves: Mutex<HashSet<Uuid>>,
}

impl HomeService {
    pub fn new(db: Option<Arc<Mutex<Database>>>, data_dir: Option<&Path>) -> Self {
        let metadata = db
            .clone()
            .and_then(|db| MetadataService::with_shared_db(db, tuning()).ok());
        let images = data_dir.and_then(|dir| ImageCache::new(dir.join("images")).ok());
        let variants = data_dir
            .map(|dir| dir.join("image-variants"))
            .filter(|dir| std::fs::create_dir_all(dir).is_ok());
        if let Some(dir) = variants.clone() {
            std::thread::spawn(move || prune_variants(&dir));
        }
        let cores = std::thread::available_parallelism().map_or(4, |cores| cores.get());
        Self {
            records: Mutex::default(),
            lookups: Mutex::default(),
            db,
            metadata,
            images,
            registry: Mutex::new(Registry::default()),
            variants,
            decode_slots: Semaphore::new((cores / 2).clamp(2, 6)),
            prepared: Mutex::default(),
            prepare_slots: Semaphore::new(3),
            prepare_round: Default::default(),
            sample: std::env::var("CHEZ_HARUO_CINEMA_SAMPLE").as_deref() == Ok("1"),
            sample_saves: Mutex::new(HashSet::new()),
        }
    }

    async fn snapshot(&self, refresh: bool) -> Result<HomeSnapshot, String> {
        if self.is_sample() {
            return self.sample_snapshot();
        }

        let metadata = self.metadata.as_ref().ok_or("Home data is unavailable")?;
        let query = CatalogQuery::browse();
        let (page, refresh_failed) = if refresh {
            let report = metadata
                .catalogs_report(&query)
                .await
                .map_err(|_| "Could not refresh Home")?;
            // One missing chart is not worth a warning while its provider
            // still answers for the others.
            let answered: HashSet<&str> = report
                .page
                .rows
                .iter()
                .filter(|row| row.error.is_none())
                .map(|row| row.addon_id.as_str())
                .collect();
            let failed = report
                .page
                .rows
                .iter()
                .any(|row| row.error.is_some() && !answered.contains(row.addon_id.as_str()));
            (report.page, failed)
        } else {
            let cached = metadata
                .catalogs_cached(&query)
                .await
                .map_err(|_| "Could not read saved Home content")?;
            (cached.report.page, false)
        };
        self.project_page(page, refresh_failed)
    }

    /// How many catalogs have something to show right now.
    async fn filled_catalogs(&self) -> usize {
        let Some(metadata) = self.metadata.as_ref().filter(|_| !self.is_sample()) else {
            return 0;
        };
        metadata
            .catalogs_cached(&CatalogQuery::browse())
            .await
            .map_or(0, |cached| {
                let rows = &cached.report.page.rows;
                rows.iter().filter(|row| !row.entries.is_empty()).count()
            })
    }

    pub(crate) fn note_ranks(&self, rows: &[CatalogRow]) {
        if let Ok(mut registry) = self.registry.lock() {
            registry.note_ranks(rows.iter());
        }
    }

    /// Titles for the welcome page, from whatever has been loaded so far.
    pub(crate) async fn welcome_cards(&self) -> Result<Vec<HomeCard>, String> {
        let metadata = self.metadata.clone().ok_or("Home data is unavailable")?;
        let mut page = metadata
            .catalogs_cached(&CatalogQuery::browse())
            .await
            .map_err(|_| "Could not read saved Home content")?
            .report
            .page;
        // A chart of what is on television this week leads with decades-old
        // daily shows, which says little about what people love.
        page.rows.retain(|row| !row.catalog_id.contains("airing"));
        let (entries, candidates) = candidates(&page, &HashMap::new());
        // Known by name, so that they lead wherever a catalog has them.
        let famous: HashSet<MediaId> = entries
            .iter()
            .filter(|(_, entry)| recommend::is_famous(&entry.item.title))
            .map(|(id, _)| (*id).clone())
            .collect();
        let year = u16::try_from(chrono::Utc::now().year()).unwrap_or(u16::MAX);
        let chosen: Vec<_> = recommend::welcome(&candidates, &famous, year, WELCOME_TITLES)
            .iter()
            .filter_map(|id| entries.get(id))
            .map(|entry| (entry.item.clone(), Some((*entry).clone())))
            .collect();
        self.register_cards(chosen, &HashSet::new())
    }

    /// What is known about the titles behind these cards.
    pub(crate) async fn choices(&self, ids: &[Uuid]) -> Vec<Traits> {
        let Some(metadata) = self.metadata.clone() else {
            return Vec::new();
        };
        let known = tauri::async_runtime::spawn_blocking(move || metadata.catalog_traits())
            .await
            .unwrap_or_default();
        ids.iter()
            .take(crate::taste::MAX_CHOICES)
            .filter_map(|id| self.source(*id))
            .filter_map(|source| {
                let item = source.item?;
                let anime = is_anime(&item, source.catalog.as_ref());
                Some(title_traits(&item, anime, 0, &known))
            })
            .collect()
    }

    /// The whole of Home, arranged for this viewer. `draft` holds choices
    /// that are still being made on the welcome page.
    async fn arranged(&self, draft: Option<Vec<Uuid>>) -> Result<HomeArrangement, String> {
        if self.is_sample() {
            return Ok(HomeArrangement {
                featured: Vec::new(),
                shelves: Vec::new(),
            });
        }
        let draft = match draft {
            Some(ids) => Some(self.choices(&ids).await),
            None => None,
        };
        let metadata = self.metadata.clone().ok_or("Home data is unavailable")?;
        let page = metadata
            .catalogs_cached(&CatalogQuery::browse())
            .await
            .map_err(|_| "Could not read saved Home content")?
            .report
            .page;
        let traits = tauri::async_runtime::spawn_blocking(move || metadata.catalog_traits())
            .await
            .map_err(|_| "Could not read saved Home content")?;

        let now = chrono::Utc::now();
        let day = u32::try_from(now.timestamp() / 86_400).unwrap_or_default();
        let year = u16::try_from(now.year()).unwrap_or(u16::MAX);
        let today = now.date_naive().to_string();
        let db = self.db.as_ref().ok_or("Home data is unavailable")?;
        let (signals, saved, mut shown, waiting) = {
            let db = db.lock().map_err(|_| "Home data is unavailable")?;
            let profile = crate::library::ensure_profile(&db)?;
            let shown: Shown = db
                .get_app_setting(SHOWN_KEY)
                .ok()
                .flatten()
                .and_then(|value| serde_json::from_value(value).ok())
                .unwrap_or_default();
            let taste = crate::taste::load(&db);
            let mut signals =
                viewing_signals(&db, profile.id, &traits, now.timestamp(), taste.since)?;
            add_choices(&mut signals, draft.unwrap_or(taste.choices));
            let favorites = db
                .list_favorites(profile.id)
                .map_err(|_| "Could not read the library")?;
            let saved = favorites
                .iter()
                .map(|item| item.id.clone())
                .collect::<HashSet<_>>();
            let started = signals
                .iter()
                .filter(|signal| signal.plays > 0)
                .map(|signal| &signal.traits.id)
                .collect::<HashSet<_>>();
            let waiting = favorites
                .into_iter()
                .filter(|item| !started.contains(&item.id) && !is_future_year(item))
                .take(MAX_CARDS)
                .collect::<Vec<_>>();
            if !crate::settings::personalize(&db) {
                signals.clear();
            }
            (signals, saved, shown, waiting)
        };
        let general = self.project_page(page.clone(), false)?;

        let (entries, candidates) = candidates(&page, &traits);
        if shown.day != day {
            for id in std::mem::take(&mut shown.ids) {
                *shown.counts.entry(id).or_default() += 1;
            }
            shown.day = day;
        }
        for signal in &signals {
            shown.counts.remove(&signal.traits.id.to_string());
        }
        if shown.counts.len() > 400 {
            shown.counts.clear();
        }
        let picks = recommend::recommend(&candidates, &signals, &shown.counts, year, day);
        shown.ids = picks
            .recommended
            .iter()
            .take(12)
            .map(MediaId::to_string)
            .collect();
        if let (Ok(db), Ok(value)) = (db.lock(), serde_json::to_value(&shown)) {
            let _ = db.set_app_setting(SHOWN_KEY, &value, now.timestamp());
        }

        let mut recent: Vec<(&str, &Traits)> = candidates
            .iter()
            .filter_map(|title| {
                let released = traits.get(&title.id.external_id)?.released.as_deref()?;
                (released <= today.as_str() && title.year.is_some_and(|y| y + 1 >= year))
                    .then_some((released, title))
            })
            .collect();
        recent.sort_by(|a, b| b.0.cmp(a.0).then(a.1.rank.cmp(&b.1.rank)));
        let recent: Vec<MediaId> = recent
            .into_iter()
            .take(40)
            .map(|(_, title)| title.id.clone())
            .collect();

        let mut registry = self
            .registry
            .lock()
            .map_err(|_| "Home data is unavailable")?;
        registry.knowledge = Arc::new(Knowledge {
            traits,
            scores: picks.scores,
        });
        let mut next = Registry::default();
        let mut shelf = |id: &str, name: String, ids: Vec<MediaId>| HomeShelf {
            id: id.into(),
            name,
            paginated: false,
            cards: ids
                .iter()
                .filter_map(|id| entries.get(id).copied())
                .map(|entry| live_card(&mut next, &registry, &entry.item, Some(entry), &saved))
                .collect(),
        };
        // Row names say what is in them, never how they were chosen.
        let mut shelves = Vec::new();
        shelves.push(shelf(
            "recommended",
            "Now Showing".into(),
            picks.recommended,
        ));
        for (index, (name, ids)) in picks.related.into_iter().enumerate() {
            let name = lighthouse_addon::redact_text(&name);
            shelves.push(shelf(&format!("related-{index}"), name, ids));
        }
        for (index, (genre, ids)) in picks.genres.into_iter().enumerate() {
            shelves.push(shelf(&format!("genre-{index}"), genre, ids));
        }
        shelves.push(shelf("recent", "Recently Released".into(), recent));
        shelves.push(shelf("hidden", "Hidden Gems".into(), picks.hidden));
        shelves.push(HomeShelf {
            id: "waiting".into(),
            name: "From My List".into(),
            paginated: false,
            cards: waiting
                .iter()
                .map(|item| {
                    let entry = entries.get(&item.id).copied();
                    live_card(&mut next, &registry, item, entry, &saved)
                })
                .collect(),
        });
        shelves.retain(|shelf| shelf.cards.len() >= 5);
        shelves.extend(general.shelves);

        // Only the card IDs leave the registry, so the fit is looked up there.
        let fits: HashMap<String, f32> = picks
            .relevance
            .iter()
            .filter_map(|(id, fit)| {
                let key = id.to_string();
                let card = next.ids.get(&key).or_else(|| registry.ids.get(&key))?;
                Some((card.to_string(), *fit))
            })
            .collect();
        let fit = |card: &HomeCard| fits.get(&card.id).copied().unwrap_or(0.0);
        let rows: Vec<recommend::Row> = shelves
            .iter()
            .map(|shelf| recommend::Row {
                id: &shelf.id,
                titles: shelf
                    .cards
                    .iter()
                    .map(|card| (card.id.as_str(), fit(card)))
                    .collect(),
            })
            .collect();
        let order = recommend::arrange(&rows, day);
        drop(rows);
        let shelves = order
            .into_iter()
            .map(|(index, titles)| HomeShelf {
                id: shelves[index].id.clone(),
                name: shelves[index].name.clone(),
                paginated: shelves[index].paginated,
                cards: titles
                    .into_iter()
                    .map(|at| shelves[index].cards[at].clone())
                    .collect(),
            })
            .collect();

        let known: HashSet<&MediaId> = signals.iter().map(|signal| &signal.traits.id).collect();
        let stage: Vec<&Traits> = candidates
            .iter()
            .filter(|title| {
                title.rank < 30
                    && !known.contains(&title.id)
                    && entries
                        .get(&title.id)
                        .is_some_and(|entry| entry.item.backdrop_url.is_some())
            })
            .collect();
        let featured = recommend::feature(&stage, &picks.relevance, day, FEATURED)
            .iter()
            .filter_map(|id| entries.get(id).copied())
            .map(|entry| live_card(&mut next, &registry, &entry.item, Some(entry), &saved))
            .collect();
        registry.merge(next);
        Ok(HomeArrangement { featured, shelves })
    }

    /// Titles like this one, from the catalogs already on this computer.
    async fn related(&self, id: Uuid, saved: &HashSet<MediaId>) -> Result<Vec<HomeCard>, String> {
        if self.is_sample() {
            return Ok(Vec::new());
        }
        let source = self.source(id).ok_or("This title is no longer on Home")?;
        let item = source.item.ok_or("This title is no longer on Home")?;
        let metadata = self.metadata.clone().ok_or("Home data is unavailable")?;
        let page = metadata
            .catalogs_cached(&CatalogQuery::browse())
            .await
            .map_err(|_| "Could not read saved Home content")?
            .report
            .page;
        let known = self
            .registry
            .lock()
            .map_err(|_| "Home data is unavailable")?
            .knowledge
            .clone();
        let anime = is_anime(&item, source.catalog.as_ref());
        let anchor = title_traits(&item, anime, 0, &known.traits);
        let (entries, candidates) = candidates(&page, &known.traits);
        let related = recommend::similar(&anchor, &candidates, MAX_CARDS);
        let titles = related
            .iter()
            .filter_map(|id| entries.get(id))
            .map(|entry| (entry.item.clone(), Some((*entry).clone())));
        self.register_cards(titles, saved)
    }

    /// Load what the next click needs: the full record, the logo, and the
    /// pictures. `likely` titles (under the pointer) go first and get the
    /// full-size picture; the rest give way as soon as others are asked for.
    async fn prepare(&self, ids: Vec<Uuid>, likely: bool, wide: bool) {
        use std::sync::atomic::Ordering;
        if self.is_sample() {
            return;
        }
        let round = if likely {
            0
        } else {
            self.prepare_round.fetch_add(1, Ordering::Relaxed) + 1
        };
        let current = || likely || self.prepare_round.load(Ordering::Relaxed) == round;
        let one = |id: Uuid| async move {
            let _slot = if likely {
                None
            } else {
                Some(self.prepare_slots.acquire().await.ok()?)
            };
            let fresh = |known: &mut HashMap<Uuid, bool>| {
                if known.len() > 2_000 {
                    known.clear();
                }
                match known.get(&id) {
                    Some(full) if *full || !likely => false,
                    _ => known.insert(id, likely).is_none() || likely,
                }
            };
            if !current()
                || !self
                    .prepared
                    .lock()
                    .ok()
                    .is_some_and(|mut known| fresh(&mut known))
            {
                return None;
            }
            let item = self.watch_item(id).ok()?;
            let record = self.title_record(id, &item).await;
            if let Some(detail) = &record.detail {
                let logo = detail.extras().logo_url.as_deref();
                self.set_details_art(id, logo, &detail.details().episodes);
            }
            let load = |variant: &'static str| self.artwork_of(id, variant);
            tokio::join!(load("logo"), load("landscape-2x"));
            if likely {
                load(if wide { "stage-wide" } else { "stage" }).await;
            }
            Some(())
        };
        futures::future::join_all(ids.into_iter().take(24).map(one)).await;
    }

    async fn artwork_of(&self, id: Uuid, variant: &str) {
        let _ = self.artwork(&format!("/{id}/{variant}")).await;
    }

    fn project_page(
        &self,
        page: CatalogPage,
        refresh_failed: bool,
    ) -> Result<HomeSnapshot, String> {
        let db = self.db.as_ref().ok_or("Home data is unavailable")?;
        let db = db.lock().map_err(|_| "Home data is unavailable")?;
        let profile = db
            .list_profiles()
            .map_err(|_| "Could not read the profile")?
            .into_iter()
            .next();
        let has_addons = !db
            .list_installed_extensions()
            .map_err(|_| "Could not read extensions")?
            .is_empty();
        let (progress, saved) = match &profile {
            Some(profile) => (
                db.continue_watching(profile.id, MAX_CARDS)
                    .map_err(|_| "Could not read watch progress")?,
                db.list_favorites(profile.id)
                    .map_err(|_| "Could not read the library")?
                    .into_iter()
                    .map(|item| item.id)
                    .collect::<HashSet<_>>(),
            ),
            None => (Vec::new(), HashSet::new()),
        };
        drop(db);

        let mut registry = self
            .registry
            .lock()
            .map_err(|_| "Home data is unavailable")?;
        registry.note_ranks(page.rows.iter());
        let mut next = Registry::default();
        let origins = page
            .entries()
            .map(|entry| (&entry.item.id, entry))
            .collect::<HashMap<_, _>>();
        let mut project = |item: &MediaItem| {
            live_card(
                &mut next,
                &registry,
                item,
                origins.get(&item.id).copied(),
                &saved,
            )
        };

        let mut seen = HashSet::new();
        let featured = page
            .entries()
            .filter(|entry| {
                entry.item.kind == MediaKind::Movie
                    && entry.item.backdrop_url.is_some()
                    && !is_future_year(&entry.item)
                    && !is_upcoming_catalog(&entry.addon_id, &entry.catalog_id)
            })
            .filter(|entry| seen.insert(entry.item.id.clone()))
            .take(4)
            .map(|entry| project(&entry.item))
            .collect::<Vec<_>>();
        let continue_watching = progress
            .iter()
            .map(|entry| progress_card(project(&entry.media), entry.progress, entry.episode))
            .collect::<Vec<_>>();
        let mut groups: Vec<(String, String, Vec<&CatalogRow>)> = Vec::new();
        for row in &page.rows {
            if !row
                .entries
                .iter()
                .any(|entry| is_home_kind(entry.item.kind))
            {
                continue;
            }
            let (id, label) = shelf_identity(row);
            if let Some((_, _, rows)) = groups.iter_mut().find(|(key, _, _)| *key == id) {
                rows.push(row);
            } else {
                groups.push((id, label, vec![row]));
            }
        }
        const ORDER: [&str; 10] = [
            "trending", "nfx", "hbm", "dnp", "amp", "atp", "movies", "series", "anime", "upcoming",
        ];
        // Popularity rows come from the movie and series charts of the
        // installed catalogs when no catalog offers its own.
        for (id, name, kind) in [
            ("movies", "Popular Movies", MediaKind::Movie),
            ("series", "Popular TV Shows", MediaKind::Series),
        ] {
            if groups.iter().any(|(key, _, _)| key == id) {
                continue;
            }
            let rows: Vec<&CatalogRow> = page
                .rows
                .iter()
                .filter(|row| {
                    SERVICES
                        .iter()
                        .any(|(service, _)| row.catalog_id == *service)
                        && row.catalog_kind == kind.as_str()
                })
                .collect();
            if rows.len() >= 2 {
                groups.push((id.into(), name.into(), rows));
            }
        }
        groups.sort_by_key(|(id, _, _)| {
            ORDER
                .iter()
                .position(|key| id == key)
                .unwrap_or(ORDER.len())
        });
        let mut cursors = HashMap::new();
        let mut shelves = groups
            .into_iter()
            .take(MAX_SHELVES)
            .filter(|(_, _, rows)| rows.iter().any(|row| !row.entries.is_empty()))
            .map(|(id, name, rows)| {
                let mut seen = HashSet::new();
                let blended = matches!(id.as_str(), "movies" | "series") && rows.len() > 1;
                let cards = interleave(&rows)
                    .filter(|entry| {
                        is_home_kind(entry.item.kind) && seen.insert(entry.item.id.clone())
                    })
                    .take(if blended { BLENDED_ROW } else { usize::MAX })
                    .map(|entry| live_card(&mut next, &registry, &entry.item, Some(entry), &saved))
                    .collect();
                let queries: Vec<_> = rows
                    .iter()
                    .filter(|_| !blended)
                    .filter_map(|row| CatalogQuery::browse().next_page(row))
                    .collect();
                let paginated = !queries.is_empty();
                if paginated {
                    cursors.insert(id.clone(), queries);
                }
                HomeShelf {
                    id,
                    name,
                    cards,
                    paginated,
                }
            })
            .collect::<Vec<_>>();
        if let Some(upcoming) = shelves.iter_mut().find(|shelf| shelf.id == "upcoming") {
            upcoming.cards.retain(|card| card.upcoming);
        } else {
            let mut known = HashSet::new();
            let upcoming: Vec<_> = page
                .entries()
                .filter(|entry| {
                    is_home_kind(entry.item.kind)
                        && is_future_year(&entry.item)
                        && known.insert(entry.item.id.clone())
                })
                .take(MAX_CARDS)
                .map(|entry| live_card(&mut next, &registry, &entry.item, Some(entry), &saved))
                .collect();
            if !upcoming.is_empty() {
                let index = shelves
                    .iter()
                    .position(|shelf| !ORDER.contains(&shelf.id.as_str()))
                    .unwrap_or(shelves.len());
                shelves.insert(
                    index,
                    HomeShelf {
                        id: "upcoming".into(),
                        name: "Upcoming Releases".into(),
                        cards: upcoming,
                        paginated: false,
                    },
                );
            }
        }
        registry.shelf_queries = cursors;
        let featured = if featured.is_empty() {
            continue_watching
                .first()
                .map(|entry| entry.card.clone())
                .or_else(|| {
                    shelves
                        .first()
                        .and_then(|shelf| shelf.cards.first().cloned())
                })
                .into_iter()
                .collect()
        } else {
            featured
        };

        registry.merge(next);
        Ok(HomeSnapshot {
            profile_name: profile.map(|profile| profile.name),
            featured,
            continue_watching,
            shelves,
            has_addons,
            refresh_failed,
            sample: false,
        })
    }

    fn sample_snapshot(&self) -> Result<HomeSnapshot, String> {
        let fixtures: Fixtures =
            serde_json::from_str(include_str!("../../assets/fixtures/manifest.json"))
                .map_err(|_| "Home sample is unavailable")?;
        // A release must not carry the path of the computer it was built on.
        let here = if cfg!(debug_assertions) {
            env!("CARGO_MANIFEST_DIR")
        } else {
            "."
        };
        let directory = Path::new(here).join(FIXTURE_PATH);
        let checkpoints = self
            .db
            .as_ref()
            .and_then(|database| {
                let database = database.lock().ok()?;
                let profile = database.list_profiles().ok()?.into_iter().next()?;
                database.continue_watching(profile.id, MAX_CARDS).ok()
            })
            .unwrap_or_default();
        let mut registry = self
            .registry
            .lock()
            .map_err(|_| "Home sample is unavailable")?;
        let saved = self
            .sample_saves
            .lock()
            .map_err(|_| "Home sample is unavailable")?;
        let mut next = Registry::default();
        let mut cards = Vec::new();
        let mut continue_watching = Vec::new();
        for fixture in fixtures.titles {
            let media_id =
                MediaId::new("sample", &fixture.slug).map_err(|_| "Invalid sample title")?;
            let mut media = MediaItem::new(
                media_id.clone(),
                if fixture.kind == "series" {
                    MediaKind::Series
                } else {
                    MediaKind::Movie
                },
                fixture.title.clone(),
            );
            media.description.clone_from(&fixture.description);
            let id = next.register(
                &registry,
                fixture.slug.clone(),
                Source {
                    item: Some(media),
                    catalog: None,
                    poster: Some(Artwork::Fixture(directory.join(fixture.poster))),
                    backdrop: Some(Artwork::Fixture(directory.join(fixture.backdrop))),
                    upcoming: false,
                },
            );
            let card = HomeCard {
                saved: Uuid::parse_str(&id).is_ok_and(|id| saved.contains(&id)),
                id,
                title: fixture.title,
                kind: fixture.kind,
                description: fixture.description,
                year: fixture.year,
                rating: None,
                genres: fixture.genres,
                runtime_minutes: fixture.runtime_mins,
                has_poster: true,
                has_backdrop: true,
                anime: false,
                upcoming: false,
                released: None,
                popularity: 0.0,
                trend: 0.0,
                acclaim: 0.0,
                score: 0.0,
            };
            if let Some(saved) = checkpoints.iter().find(|entry| entry.media.id == media_id) {
                continue_watching.push(progress_card(card.clone(), saved.progress, saved.episode));
            } else if let Some(progress) = fixture.progress {
                let episode = fixture.episode.map(|[season, episode]| (season, episode));
                continue_watching.push(progress_card(card.clone(), progress, episode));
            }
            cards.push((fixture.slug, fixture.shelf, card));
        }
        let featured = fixtures
            .featured_order
            .iter()
            .filter_map(|slug| {
                cards
                    .iter()
                    .find(|(id, _, _)| id == slug)
                    .map(|(_, _, card)| card.clone())
            })
            .collect();
        let shelves = [
            ("recommended", "Recommended for you"),
            ("series-to-begin", "Series to binge"),
        ]
        .into_iter()
        .filter_map(|(key, title)| {
            let cards = cards
                .iter()
                .filter(|(_, shelf, _)| shelf == key)
                .map(|(_, _, card)| card.clone())
                .collect::<Vec<_>>();
            (!cards.is_empty()).then_some(HomeShelf {
                name: title.into(),
                id: key.into(),
                paginated: false,
                cards,
            })
        })
        .collect();
        registry.merge(next);
        Ok(HomeSnapshot {
            profile_name: Some("Haruo".into()),
            featured,
            continue_watching,
            shelves,
            has_addons: true,
            refresh_failed: false,
            sample: true,
        })
    }

    fn set_saved(&self, id: Uuid, saved: bool) -> Result<(), String> {
        let source = self.source(id).ok_or("This title is no longer on Home")?;
        if self.is_sample() {
            let mut saves = self
                .sample_saves
                .lock()
                .map_err(|_| "The library is unavailable")?;
            if saved {
                saves.insert(id);
            } else {
                saves.remove(&id);
            }
            return Ok(());
        }
        let item = source.item.ok_or("This title is no longer on Home")?;
        let db = self.db.as_ref().ok_or("The library is unavailable")?;
        let db = db.lock().map_err(|_| "The library is unavailable")?;
        let profile = db
            .list_profiles()
            .map_err(|_| "Could not read the profile")?
            .into_iter()
            .next()
            .ok_or("A profile is required to save a title")?;
        if saved {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            db.upsert_media_item(&item, now)
                .map_err(|_| "Could not save the title")?;
            db.add_favorite(profile.id, &item.id, now)
                .map_err(|_| "Could not save the title")?;
        } else {
            db.remove_favorite(profile.id, &item.id)
                .map_err(|_| "Could not remove the saved title")?;
        }
        Ok(())
    }

    fn source(&self, id: Uuid) -> Option<Source> {
        self.registry.lock().ok()?.sources.get(&id).cloned()
    }

    pub(crate) fn watch_item(&self, id: Uuid) -> Result<MediaItem, String> {
        self.source(id)
            .and_then(|source| source.item)
            .ok_or_else(|| "This title is no longer on Home".into())
    }

    pub(crate) fn shelf_queries(&self, shelf: &str) -> Result<Vec<CatalogQuery>, String> {
        self.registry
            .lock()
            .map_err(|_| "Catalog state is unavailable")?
            .shelf_queries
            .get(shelf)
            .cloned()
            .ok_or_else(|| "This collection has no further pages.".into())
    }

    pub(crate) fn is_upcoming(&self, id: Uuid) -> bool {
        self.source(id).is_some_and(|source| source.upcoming)
    }

    pub(crate) fn mark_upcoming(&self, cards: &mut [HomeCard]) {
        if let Ok(mut registry) = self.registry.lock() {
            for card in cards {
                card.upcoming = true;
                if let Some(source) = Uuid::parse_str(&card.id)
                    .ok()
                    .and_then(|id| registry.sources.get_mut(&id))
                {
                    source.upcoming = true;
                }
            }
        }
    }

    pub(crate) fn is_sample(&self) -> bool {
        self.sample
            && self
                .db
                .as_ref()
                .and_then(|db| db.lock().ok())
                .is_none_or(|db| crate::settings::sample_enabled(Some(&db)))
    }

    pub(crate) fn metadata(&self) -> Option<&MetadataService> {
        self.metadata.as_ref()
    }

    pub(crate) fn register_cards(
        &self,
        entries: impl IntoIterator<Item = (MediaItem, Option<CatalogEntry>)>,
        saved: &HashSet<MediaId>,
    ) -> Result<Vec<HomeCard>, String> {
        let mut registry = self
            .registry
            .lock()
            .map_err(|_| "Artwork registry is unavailable")?;
        let mut next = Registry::default();
        let mut seen = HashSet::new();
        let cards = entries
            .into_iter()
            .filter(|(item, _)| is_home_kind(item.kind) && seen.insert(item.id.clone()))
            .take(2_000)
            .map(|(item, entry)| live_card(&mut next, &registry, &item, entry.as_ref(), saved))
            .collect();
        registry.merge(next);
        Ok(cards)
    }

    pub(crate) fn register_progress(
        &self,
        entries: Vec<lighthouse_db::ContinueWatchingItem>,
        saved: &HashSet<MediaId>,
    ) -> Result<Vec<HomeProgress>, String> {
        let mut registry = self
            .registry
            .lock()
            .map_err(|_| "Artwork registry is unavailable")?;
        let mut next = Registry::default();
        let progress = entries
            .into_iter()
            .map(|entry| {
                progress_card(
                    live_card(&mut next, &registry, &entry.media, None, saved),
                    entry.progress,
                    entry.episode,
                )
            })
            .collect();
        registry.merge(next);
        Ok(progress)
    }

    /// Everything known about a title: saved catalog data first, then
    /// installed extensions, then the public episode guide for series
    /// that no extension can describe. Complete records are kept in
    /// memory so hover, details, and Play share one lookup.
    pub(crate) async fn title_record(&self, id: Uuid, item: &MediaItem) -> Arc<TitleRecord> {
        if self.is_sample() {
            return Arc::default();
        }
        if let Some(record) = self.saved_record(item) {
            return record;
        }
        // Hover, details and Play often ask at the same time.
        let gate = {
            let mut lookups = self
                .lookups
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            lookups.retain(|_, gate| Arc::strong_count(gate) > 1);
            lookups.entry(item.id.clone()).or_default().clone()
        };
        let _asking = gate.lock().await;
        if let Some(record) = self.saved_record(item) {
            return record;
        }
        let record = Arc::new(self.find_title_record(id, item).await);
        if let Ok(mut records) = self.records.lock() {
            if records.len() >= RECORDS {
                records.retain(|_, (saved, _)| saved.elapsed() < RECORD_TTL);
                if records.len() >= RECORDS {
                    records.clear();
                }
            }
            records.insert(item.id.clone(), (Instant::now(), record.clone()));
        }
        record
    }

    /// Titles are about to be shown in another language.
    pub(crate) fn forget_records(&self) {
        if let Ok(mut records) = self.records.lock() {
            records.clear();
        }
    }

    fn saved_record(&self, item: &MediaItem) -> Option<Arc<TitleRecord>> {
        let records = self.records.lock().ok()?;
        let (saved, record) = records.get(&item.id)?;
        let complete = record.detail.as_ref().is_some_and(|detail| {
            item.kind != MediaKind::Series || !detail.details().episodes.is_empty()
        });
        let life = if complete { RECORD_TTL } else { INCOMPLETE_TTL };
        (saved.elapsed() < life).then(|| record.clone())
    }

    /// The ID most playback and subtitle extensions share, if a catalog
    /// already gave it. Local reads only.
    pub(crate) fn known_imdb_id(&self, item: &MediaItem) -> Option<String> {
        if is_imdb_id(&item.id.external_id) {
            return Some(item.id.external_id.clone());
        }
        self.metadata()?.catalog_facts(item)?.imdb_id
    }

    async fn find_title_record(&self, id: Uuid, item: &MediaItem) -> TitleRecord {
        let Some(metadata) = self.metadata() else {
            return TitleRecord::default();
        };
        let facts = metadata.catalog_facts(item);
        let imdb_id = facts
            .as_ref()
            .and_then(|facts| facts.imdb_id.clone())
            .or_else(|| is_imdb_id(&item.id.external_id).then(|| item.id.external_id.clone()));
        let trailer = facts.as_ref().and_then(|facts| facts.trailer.clone());
        let age_rating = facts.as_ref().and_then(|facts| facts.age_rating.clone());
        let record = |detail: Option<DetailedDetailResult>| TitleRecord {
            detail,
            imdb_id: imdb_id.clone(),
            trailer: trailer.clone(),
            age_rating: age_rating.clone(),
        };
        let from_catalog = || {
            facts.as_ref().and_then(|facts| {
                metadata
                    .catalog_detail(item, facts)
                    .ok()
                    .map(DetailedDetailResult::from_detail_result)
            })
        };

        // A full catalog record already has everything a details page
        // and Play need. No request is worth waiting for.
        let sufficient = facts.as_ref().is_some_and(|facts| match item.kind {
            MediaKind::Series => !facts.detailed.details.episodes.is_empty(),
            _ => {
                facts.detailed.details.item.description.is_some()
                    && (facts.detailed.playback.default_video_id.is_some()
                        || is_imdb_id(&item.id.external_id))
            }
        });
        if sufficient {
            return record(from_catalog());
        }

        let provider = self.provider_detail(id, item);
        let numbered_elsewhere = item.id.external_id.starts_with("kitsu:");
        let detail = if item.kind == MediaKind::Series && !numbered_elsewhere {
            let guide = metadata.episode_guide(item, imdb_id.as_deref());
            first_with_episodes(
                provider,
                async { guide.await.ok() },
                Duration::from_millis(700),
                Duration::from_millis(1_200),
            )
            .await
        } else {
            tokio::time::timeout(Duration::from_secs(9), provider)
                .await
                .ok()
                .flatten()
        };
        let detail = match detail {
            Some(detail) if !numbered_elsewhere && lacks_stills(&detail) => {
                Some(with_stills(detail, metadata.episode_guide(item, imdb_id.as_deref())).await)
            }
            detail => detail,
        };
        match (detail, &facts) {
            (Some(detail), Some(facts)) => {
                let mut detail = DetailedDetailResult::from_detail_result(detail);
                detail.detailed = merge_richer_detailed_details(&facts.detailed, detail.detailed);
                record(Some(detail))
            }
            (Some(detail), None) => record(Some(DetailedDetailResult::from_detail_result(detail))),
            (None, _) => record(from_catalog()),
        }
    }

    /// Details from the extensions associated with this title.
    async fn provider_detail(&self, id: Uuid, item: &MediaItem) -> Option<DetailResult> {
        let metadata = self.metadata()?;
        let catalog = self.source(id).and_then(|source| source.catalog);
        if let Some(entry) = &catalog {
            if let Ok(detail) = metadata.details(entry).await {
                return Some(detail);
            }
        }

        let kind = match item.kind {
            MediaKind::Movie => "movie",
            MediaKind::Series => "series",
            _ => return None,
        };
        let provenance = self
            .db
            .as_ref()
            .and_then(|db| db.lock().ok()?.list_media_provenance(&item.id).ok())
            .unwrap_or_default();
        let mut providers = provenance
            .into_iter()
            .filter_map(|row| row.addon_id)
            .collect::<Vec<_>>();
        // IMDb IDs are shared across extensions. Provider-specific IDs
        // are only sent to a provider already associated with the item.
        if item.id.provider == "imdb" {
            providers.extend(
                metadata
                    .list_extensions()
                    .ok()?
                    .into_iter()
                    .filter(|extension| {
                        extension.enabled()
                            && extension.manifest.as_ref().is_some_and(|manifest| {
                                manifest.supports("meta", kind, Some(&item.id.external_id))
                            })
                    })
                    .map(|extension| extension.record.id),
            );
        }
        let mut tried = HashSet::new();
        if let Some(entry) = catalog {
            tried.insert(entry.addon_id);
        }
        let mut requests = tokio::task::JoinSet::new();
        for addon in providers
            .into_iter()
            .filter(|id| tried.insert(id.clone()))
            .take(3)
        {
            let metadata = metadata.clone();
            let item = item.clone();
            requests.spawn(async move {
                metadata
                    .details_by_id(&addon, item.kind, &item.id.external_id)
                    .await
                    .ok()
            });
        }
        while let Some(result) = requests.join_next().await {
            if let Ok(Some(detail)) = result {
                return Some(detail);
            }
        }
        None
    }

    pub(crate) fn set_details_art(
        &self,
        id: Uuid,
        logo: Option<&str>,
        episodes: &[lighthouse_core::Episode],
    ) {
        let mut art = HashMap::new();
        if let Some(logo) = logo {
            art.insert("logo".into(), Artwork::Remote(logo.into()));
        }
        for episode in episodes {
            if let Some(url) = &episode.thumbnail_url {
                art.insert(
                    format!(
                        "episode-{}-{}",
                        episode.season_number, episode.episode_number
                    ),
                    Artwork::Remote(url.clone()),
                );
            }
        }
        if let Ok(mut registry) = self.registry.lock() {
            if registry.sources.contains_key(&id) {
                registry.details_art.insert(id, art);
            }
        }
    }

    async fn artwork(&self, uri: &str) -> Option<(Vec<u8>, &'static str)> {
        let mut parts = uri.trim_start_matches('/').split('/');
        let id = Uuid::parse_str(parts.next()?).ok()?;
        let source = self.source(id)?;
        let variant = parts.next()?;
        let (art, width) = match variant {
            "poster" => (source.poster, 224),
            "poster-2x" => (source.poster, 448),
            "thumb" => (source.poster, 168),
            "landscape" => (source.backdrop, 672),
            "landscape-2x" => (source.backdrop, 1008),
            "stage" => (source.backdrop, 1920),
            "stage-wide" => (source.backdrop, 2560),
            variant => (
                self.registry
                    .lock()
                    .ok()?
                    .details_art
                    .get(&id)?
                    .get(variant)
                    .cloned(),
                if variant == "logo" { 720 } else { 480 },
            ),
        };
        if parts.next().is_some() {
            return None;
        }
        let art = art?;
        let logo = variant == "logo";
        let saved = match (&art, &self.variants) {
            (Artwork::Remote(url), Some(dir)) => Some(dir.join(variant_name(url, width, logo))),
            _ => None,
        };
        if let Some(path) = saved.clone() {
            let mime = if logo { "image/png" } else { "image/jpeg" };
            let bytes = tauri::async_runtime::spawn_blocking(move || std::fs::read(path).ok())
                .await
                .ok()?;
            if let Some(bytes) = bytes.filter(|bytes| !bytes.is_empty()) {
                return Some((bytes, mime));
            }
        }
        let path = match &art {
            Artwork::Remote(url) => {
                let images = self.images.as_ref()?;
                let sized = sized_url(url, width, logo);
                match images.fetch(sized.as_deref().unwrap_or(url)).await {
                    Ok(path) => path,
                    // The size may not exist for this image.
                    Err(_) if sized.is_some() => images.fetch(url).await.ok()?,
                    Err(_) => return None,
                }
            }
            Artwork::Fixture(path) => path.clone(),
        };
        let _permit = self.decode_slots.acquire().await.ok()?;
        tauri::async_runtime::spawn_blocking(move || {
            let (bytes, mime, resized) = encode_art(&path, &art, width, logo)?;
            if let Some(target) = saved.filter(|_| resized) {
                let partial = target.with_extension(format!("{}.part", Uuid::new_v4().simple()));
                if std::fs::write(&partial, &bytes).is_err()
                    || std::fs::rename(&partial, &target).is_err()
                {
                    let _ = std::fs::remove_file(&partial);
                }
            }
            Some((bytes, mime))
        })
        .await
        .ok()?
    }
}

const SERVICES: [(&str, &str); 5] = [
    ("nfx", "Netflix"),
    ("hbm", "HBO Max"),
    ("dnp", "Disney+"),
    ("amp", "Prime Video"),
    ("atp", "Apple TV"),
];

/// First of every row, then second of every row, and so on, so a shelf
/// built from several charts keeps the top of each near its start.
fn interleave<'a>(rows: &[&'a CatalogRow]) -> impl Iterator<Item = &'a CatalogEntry> {
    let rows = rows.to_vec();
    let longest = rows.iter().map(|row| row.entries.len()).max().unwrap_or(0);
    (0..longest).flat_map(move |index| {
        rows.clone()
            .into_iter()
            .filter_map(move |row| row.entries.get(index))
    })
}

/// Every saved title that can be suggested, best catalog place first.
fn candidates<'a>(
    page: &'a CatalogPage,
    known: &HashMap<String, TitleTraits>,
) -> (HashMap<&'a MediaId, &'a CatalogEntry>, Vec<Traits>) {
    let mut entries: HashMap<&MediaId, &CatalogEntry> = HashMap::new();
    let mut candidates: HashMap<&MediaId, Traits> = HashMap::new();
    for row in &page.rows {
        for (index, entry) in row.entries.iter().enumerate() {
            let item = &entry.item;
            if !is_home_kind(item.kind)
                || item.poster_url.is_none()
                || is_future_year(item)
                || is_upcoming_catalog(&entry.addon_id, &entry.catalog_id)
            {
                continue;
            }
            let rank = index as u32;
            entries.entry(&item.id).or_insert(entry);
            candidates
                .entry(&item.id)
                .and_modify(|title| title.rank = title.rank.min(rank))
                .or_insert_with(|| title_traits(item, is_anime(item, Some(entry)), rank, known));
        }
    }
    let mut candidates: Vec<Traits> = candidates.into_values().collect();
    candidates.sort_by(|a, b| (a.rank, &a.id.external_id).cmp(&(b.rank, &b.id.external_id)));
    (entries, candidates)
}

fn title_traits(
    item: &MediaItem,
    anime: bool,
    rank: u32,
    known: &HashMap<String, TitleTraits>,
) -> Traits {
    let facts = known.get(&item.id.external_id).cloned().unwrap_or_default();
    Traits {
        id: item.id.clone(),
        kind: item.kind,
        anime,
        genres: crate::genres::normalize(&item.genres),
        themes: item
            .description
            .as_deref()
            .map(crate::genres::themes)
            .unwrap_or_default(),
        people: facts.cast,
        directors: facts.directors,
        country: facts.country,
        year: item.year,
        rating: item.rating,
        rank,
    }
}

/// First choices, joined with what was watched since.
fn add_choices(signals: &mut Vec<Signal>, choices: Vec<Traits>) {
    for traits in choices {
        if let Some(signal) = signals.iter_mut().find(|s| s.traits.id == traits.id) {
            signal.chosen = true;
        } else {
            signals.push(Signal {
                traits,
                completion: 0.0,
                plays: 0,
                days_ago: 0.0,
                saved: false,
                dismissed: false,
                chosen: true,
            });
        }
    }
}

/// `since` leaves out what was watched before the viewer started over.
fn viewing_signals(
    db: &Database,
    profile: Uuid,
    traits: &HashMap<String, TitleTraits>,
    now: i64,
    since: i64,
) -> Result<Vec<Signal>, String> {
    let days = |updated: i64| (now - updated).max(0) as f64 / 86_400.0;
    let dismissed: HashSet<MediaId> = db
        .list_continue_watching_dismissals(profile)
        .map_err(|_| "Could not read the library")?
        .into_iter()
        .map(|entry| entry.media_id)
        .collect();
    let mut signals: HashMap<MediaId, Signal> = HashMap::new();
    for entry in db
        .list_all_playback_progress(profile)
        .map_err(|_| "Could not read watch progress")?
        .into_iter()
        .filter(|entry| entry.updated_at >= since)
    {
        let fraction = if entry.progress.is_finished() {
            1.0
        } else {
            entry.progress.fraction()
        };
        let item = &entry.media;
        let signal = signals.entry(item.id.clone()).or_insert_with(|| Signal {
            traits: title_traits(item, is_anime(item, None), 0, traits),
            completion: 0.0,
            plays: 0,
            days_ago: days(entry.updated_at),
            saved: false,
            dismissed: dismissed.contains(&item.id),
            chosen: false,
        });
        let plays = f64::from(signal.plays);
        signal.completion = (signal.completion * plays + fraction) / (plays + 1.0);
        signal.plays += 1;
        signal.days_ago = signal.days_ago.min(days(entry.updated_at));
    }
    for item in db
        .list_favorites(profile)
        .map_err(|_| "Could not read the library")?
    {
        signals
            .entry(item.id.clone())
            .or_insert_with(|| Signal {
                traits: title_traits(&item, is_anime(&item, None), 0, traits),
                completion: 0.0,
                plays: 0,
                days_ago: 0.0,
                saved: false,
                dismissed: false,
                chosen: false,
            })
            .saved = true;
    }
    let mut signals: Vec<Signal> = signals.into_values().collect();
    signals.sort_by(|a, b| {
        a.days_ago
            .total_cmp(&b.days_ago)
            .then_with(|| a.traits.id.external_id.cmp(&b.traits.id.external_id))
    });
    signals.truncate(400);
    Ok(signals)
}

fn live_card(
    next: &mut Registry,
    previous: &Registry,
    item: &MediaItem,
    catalog: Option<&CatalogEntry>,
    saved: &HashSet<MediaId>,
) -> HomeCard {
    let mut item = item.clone();
    item.title = known::shown_title(&item.id.external_id, &item.title);
    let item = &item;
    let id = next.register(
        previous,
        item.id.to_string(),
        Source {
            item: Some(item.clone()),
            catalog: catalog.cloned(),
            poster: item.poster_url.clone().map(Artwork::Remote),
            backdrop: item.backdrop_url.clone().map(Artwork::Remote),
            upcoming: is_future_year(item)
                || catalog
                    .is_some_and(|entry| is_upcoming_catalog(&entry.addon_id, &entry.catalog_id)),
        },
    );
    let rank = previous.ranks.get(&item.id);
    let facts = known::known(&item.id.external_id).unwrap_or_default();
    // Below every chart: the best place in any other list.
    let elsewhere = -(rank.map_or(60_000, |rank| rank.place) as f32) - 10_000.0;
    HomeCard {
        id,
        released: facts.released,
        // A measured number first, then the place in a chart.
        popularity: facts
            .popularity
            .or_else(|| Some(-(rank?.popular? as f32) - 1.0))
            .unwrap_or(elsewhere),
        trend: rank
            .and_then(|rank| Some(1e7 - rank.trending? as f32))
            .or(facts.watching)
            .or_else(|| Some(-(rank?.popular? as f32) - 1.0))
            .unwrap_or(elsewhere),
        // A handful of enthusiasts does not outrank a classic.
        acclaim: item.rating.unwrap_or(0.0) - if facts.proven { 0.0 } else { 1.0 },
        score: previous
            .knowledge
            .scores
            .get(&item.id)
            .copied()
            .unwrap_or_default(),
        title: item.title.clone(),
        kind: item.kind.as_str().into(),
        description: item.description.clone(),
        year: item.year,
        rating: item.rating,
        genres: crate::genres::normalize(&item.genres),
        runtime_minutes: None,
        has_poster: item.poster_url.is_some(),
        has_backdrop: item.backdrop_url.is_some(),
        anime: is_anime(item, catalog),
        upcoming: is_future_year(item)
            || catalog.is_some_and(|entry| is_upcoming_catalog(&entry.addon_id, &entry.catalog_id)),
        saved: saved.contains(&item.id),
    }
}

pub(crate) fn is_anime(item: &MediaItem, catalog: Option<&CatalogEntry>) -> bool {
    item.id.external_id.starts_with("kitsu:")
        || catalog.is_some_and(|entry| {
            entry.addon_kind == "anime"
                || entry.catalog_kind == "anime"
                || entry.addon_id == "community.anime.kitsu"
        })
        || item
            .genres
            .iter()
            .any(|genre| genre.eq_ignore_ascii_case("anime"))
}

fn is_future_year(item: &MediaItem) -> bool {
    item.year
        .is_some_and(|year| i32::from(year) > chrono::Utc::now().year())
}

fn is_upcoming_catalog(addon: &str, id: &str) -> bool {
    addon == "tmdb-addon" && matches!(id, "tmdb.upcoming" | "upcoming")
}

fn shelf_identity(row: &CatalogRow) -> (String, String) {
    let key = row.catalog_id.as_str();
    let service = SERVICES
        .iter()
        .find(|(id, _)| row.addon_id == "pw.ers.netflix-catalog" && *id == key);
    let group = match (row.addon_id.as_str(), key, row.catalog_kind.as_str()) {
        _ if service.is_some() => service.copied(),
        ("community.anime.kitsu", "kitsu-anime-popular", _) => Some(("anime", "Anime")),
        ("tmdb-addon", "tmdb.trending" | "trending", _) => Some(("trending", "Trending Now")),
        ("tmdb-addon", "tmdb.top" | "tmdb.popular" | "popular", "movie") => {
            Some(("movies", "Popular Movies"))
        }
        ("tmdb-addon", "tmdb.top" | "tmdb.popular" | "popular", "series") => {
            Some(("series", "Popular TV Shows"))
        }
        (addon, id, _) if is_upcoming_catalog(addon, id) => Some(("upcoming", "Upcoming Releases")),
        _ => None,
    };
    group
        .map(|(id, name)| (id.into(), name.into()))
        .unwrap_or_else(|| {
            (
                lighthouse_metadata::CatalogKey::of_row(row).row_id(),
                row.catalog_name.clone(),
            )
        })
}

fn is_home_kind(kind: MediaKind) -> bool {
    matches!(kind, MediaKind::Movie | MediaKind::Series)
}

fn progress_card(
    card: HomeCard,
    progress: WatchProgress,
    episode: Option<(u32, u32)>,
) -> HomeProgress {
    HomeProgress {
        card,
        fraction: progress.fraction(),
        remaining_minutes: (progress.duration_secs > 0.0).then(|| {
            ((progress.duration_secs - progress.position_secs).max(0.0) / 60.0).ceil() as u32
        }),
        season: episode.map(|(season, _)| season),
        episode: episode.map(|(_, episode)| episode),
    }
}

/// Ask image hosts for a suitable size. Originals can be ten times larger
/// than anything the interface shows.
fn sized_url(url: &str, width: u32, logo: bool) -> Option<String> {
    let (_, rest) = url.split_once("://image.tmdb.org/t/p/")?;
    let (current, file) = rest.split_once('/')?;
    let size = match width {
        _ if logo => "w500",
        0..=224 => "w342",
        225..=480 => "w500",
        481..=780 => "w780",
        781..=1280 => "w1280",
        1281..=1920 => "w1920_and_h1080_multi_faces",
        _ => "original",
    };
    (current != size).then(|| format!("https://image.tmdb.org/t/p/{size}/{file}"))
}

/// Stable file name for a resized image. The URL itself is never written.
fn variant_name(url: &str, width: u32, logo: bool) -> String {
    use std::hash::{Hash, Hasher};
    let digest = |salt: u8| {
        let mut hasher = std::hash::DefaultHasher::new();
        (salt, url, width).hash(&mut hasher);
        hasher.finish()
    };
    let kind = if logo { "png" } else { "jpg" };
    format!("{:016x}{:016x}.{kind}", digest(1), digest(2))
}

/// Keep the resized copies within a fixed size, oldest first.
fn prune_variants(dir: &Path) {
    const LIMIT: u64 = 256 * 1024 * 1024;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let info = entry.metadata().ok().filter(|info| info.is_file())?;
            Some((info.modified().ok()?, info.len(), entry.path()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|(_, size, _)| size).sum();
    if total <= LIMIT {
        return;
    }
    files.sort();
    for (_, size, path) in files {
        if total <= LIMIT * 3 / 4 {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total -= size;
        }
    }
}

/// The image at `width`, its type, and whether it had to be resized.
fn encode_art(
    path: &Path,
    art: &Artwork,
    width: u32,
    logo: bool,
) -> Option<(Vec<u8>, &'static str, bool)> {
    let mut bytes = std::fs::read(path).ok();
    if bytes.is_none() && matches!(art, Artwork::Fixture(_)) {
        let encoded = std::fs::read(path.with_extension("jpg.b64")).ok()?;
        let encoded = encoded
            .into_iter()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect::<Vec<_>>();
        bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok();
    }
    let bytes = bytes?;
    let reader = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .ok()?;
    let format = reader.format()?;
    let (source, height) = reader.into_dimensions().ok()?;
    if source > 8192 || height > 8192 {
        return None;
    }
    let mime = match format {
        image::ImageFormat::Jpeg => Some("image/jpeg"),
        image::ImageFormat::Png => Some("image/png"),
        image::ImageFormat::WebP => Some("image/webp"),
        _ => None,
    };
    if let Some(mime) = mime.filter(|_| source <= width + width / 8 && height <= width * 2) {
        return Some((bytes, mime, false));
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let decoded = reader.decode().ok()?;
    let resized = decoded.resize(
        width.min(decoded.width()),
        width * 2,
        image::imageops::FilterType::Lanczos3,
    );
    let mut output = Vec::new();
    if logo {
        resized
            .write_to(
                &mut std::io::Cursor::new(&mut output),
                image::ImageFormat::Png,
            )
            .ok()?;
        return Some((output, "image/png", true));
    }
    let resized = resized.into_rgb8();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, 86)
        .encode_image(&resized)
        .ok()?;
    Some((output, "image/jpeg", true))
}

pub async fn artwork_response(home: &HomeService, path: &str) -> Response<Vec<u8>> {
    let mut response = Response::new(Vec::new());
    if let Some((bytes, mime)) = home.artwork(path).await {
        response
            .headers_mut()
            .insert("Content-Type", mime.parse().unwrap());
        response.headers_mut().insert(
            "Cache-Control",
            "private, max-age=86400, immutable".parse().unwrap(),
        );
        response
            .headers_mut()
            .insert("Access-Control-Allow-Origin", "*".parse().unwrap());
        *response.body_mut() = bytes;
    } else {
        *response.status_mut() = StatusCode::NOT_FOUND;
    }
    response
}

#[tauri::command]
pub async fn home_snapshot(
    refresh: bool,
    retry: Option<bool>,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<HomeSnapshot, String> {
    if !refresh || state.home.is_sample() {
        return state.home.snapshot(false).await;
    }
    if let Some(metadata) = state.home.metadata().filter(|_| retry == Some(true)) {
        metadata.retry_failed_catalogs();
    }
    // Rows appear as their catalogs answer. The slowest provider only
    // delays its own row.
    let mut filled = state.home.filled_catalogs().await;
    let update = state.home.snapshot(true);
    tokio::pin!(update);
    for pause in [300, 400, 600, 1_000, 2_000, 4_000] {
        tokio::select! {
            result = &mut update => return result,
            () = tokio::time::sleep(Duration::from_millis(pause)) => {}
        }
        let now = state.home.filled_catalogs().await;
        if now > filled {
            filled = now;
            if let Ok(snapshot) = state.home.snapshot(false).await {
                let _ = app.emit("home-progress", snapshot);
            }
        }
    }
    update.await
}

#[tauri::command]
pub async fn home_personal(
    draft: Option<Vec<Uuid>>,
    state: tauri::State<'_, AppState>,
) -> Result<HomeArrangement, String> {
    state.home.arranged(draft).await
}

#[tauri::command]
pub async fn title_related(
    id: Uuid,
    state: tauri::State<'_, AppState>,
) -> Result<Vec<HomeCard>, String> {
    let saved = crate::library::saved_ids(&state)?;
    state.home.related(id, &saved).await
}

/// Make titles ready before they are opened. Never reports a failure: the
/// details page asks again for whatever is missing.
#[tauri::command]
pub async fn titles_prepare(
    ids: Vec<Uuid>,
    likely: bool,
    wide: bool,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    state.home.prepare(ids, likely, wide).await;
    Ok(())
}

#[tauri::command]
pub fn home_set_saved(
    id: Uuid,
    saved: bool,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    state.home.set_saved(id, saved)
}

#[derive(Deserialize)]
struct Fixtures {
    featured_order: Vec<String>,
    titles: Vec<Fixture>,
}

#[derive(Deserialize)]
struct Fixture {
    slug: String,
    title: String,
    shelf: String,
    kind: String,
    year: Option<u16>,
    genres: Vec<String>,
    runtime_mins: Option<u32>,
    description: Option<String>,
    poster: String,
    backdrop: String,
    progress: Option<WatchProgress>,
    episode: Option<[u32; 2]>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_originals_are_requested_at_display_size() {
        let original = "https://image.tmdb.org/t/p/original/a.jpg";
        assert_eq!(
            sized_url(original, 672, false).as_deref(),
            Some("https://image.tmdb.org/t/p/w780/a.jpg")
        );
        assert_eq!(sized_url(original, 2560, false), None);
        assert_eq!(sized_url("https://example.org/a.jpg", 672, false), None);
        assert_ne!(
            variant_name(original, 672, false),
            variant_name(original, 1008, false)
        );
    }

    #[test]
    fn cached_progress_does_not_expose_artwork_urls_and_keeps_card_identity() {
        let db = Database::open_in_memory().unwrap();
        let profile = lighthouse_core::Profile::new("Test viewer");
        let id = MediaId::new("test", "tt0000001").unwrap();
        let mut film = MediaItem::new(id, MediaKind::Movie, "Saved film");
        film.backdrop_url = Some("https://example.org/image.jpg?token=private".into());
        db.create_profile(&profile, 1).unwrap();
        db.upsert_media_item(&film, 1).unwrap();
        db.save_playback_progress(
            profile.id,
            &film.id,
            None,
            WatchProgress::new(60.0, 180.0).unwrap(),
            2,
        )
        .unwrap();
        let db = Arc::new(Mutex::new(db));
        let mut home = HomeService::new(Some(db), None);
        home.sample = false;

        let first = home.project_page(CatalogPage::default(), false).unwrap();
        let entry = &first.continue_watching[0];
        assert_eq!(entry.remaining_minutes, Some(2));
        assert_eq!(first.featured[0].id, entry.card.id);
        assert!(!serde_json::to_string(&first)
            .unwrap()
            .contains("token=private"));

        let card_id = Uuid::parse_str(&entry.card.id).unwrap();
        home.set_saved(card_id, true).unwrap();
        let second = home.project_page(CatalogPage::default(), false).unwrap();
        assert_eq!(second.featured[0].id, entry.card.id);
        assert!(second.featured[0].saved);
    }
}
