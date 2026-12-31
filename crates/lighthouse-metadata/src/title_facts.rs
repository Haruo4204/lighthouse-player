//! Descriptive title data that does not depend on an extension's `meta`
//! resource.
//!
//! Two sources:
//!
//! - [`MetadataService::catalog_facts`]: catalog responses usually carry
//!   the full record (cast, logo, runtime, IMDb ID, sometimes episodes).
//!   Reading the saved response avoids a second request entirely.
//! - [`MetadataService::episode_guide`]: many catalog extensions list
//!   series under IMDb IDs without serving episode lists, which leaves
//!   nothing to play. TVmaze publishes an open, keyless API with IMDb
//!   lookup (CC BY-SA, <https://www.tvmaze.com/api>). Only the IMDb ID
//!   (or the title, when no ID is known) is sent.

use std::time::Duration;

use lighthouse_addon::{
    fetch_json_with_timeout, trust_class_for_base, AddonError, MetaDetail, TrustClass,
};
use lighthouse_core::{MediaIdentity, MediaItem, MediaKind, Season};
use serde_json::{json, Value};
use url::Url;

use crate::addon::{detail_into_detailed_details, DetailedMediaDetails};
use crate::image_cache::sha256_hex;
use crate::service::{
    expiry, now_secs, unwrap_cached_payload, wrap_cached_payload, DetailResult, MetadataService,
    ServiceError,
};

/// Attribution id used as `DetailResult::addon_id` for guide results.
pub const EPISODE_GUIDE_ID: &str = "tvmaze";
const GUIDE_BASE: &str = "https://api.tvmaze.com/";
const GUIDE_TIMEOUT: Duration = Duration::from_secs(6);
const GUIDE_FRESH_SECS: i64 = 12 * 60 * 60;
const GUIDE_KEEP_SECS: i64 = 14 * 24 * 60 * 60;

/// What the saved catalog responses already know about a title.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogFacts {
    pub detailed: DetailedMediaDetails,
    pub imdb_id: Option<String>,
    /// YouTube ID of the first trailer the catalog listed.
    pub trailer: Option<String>,
    pub age_rating: Option<String>,
}

/// Comparable facts from the saved catalogs, for local recommendations
/// and release-date sorting.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TitleTraits {
    pub cast: Vec<String>,
    pub directors: Vec<String>,
    pub country: Option<String>,
    /// ISO release date.
    pub released: Option<String>,
}

fn names(value: Option<&Value>, limit: usize) -> Vec<String> {
    let list = match value {
        Some(Value::Array(list)) => list.as_slice(),
        Some(single @ Value::String(_)) => std::slice::from_ref(single),
        _ => return Vec::new(),
    };
    list.iter()
        .filter_map(|entry| entry.as_str().or_else(|| text(entry, "name")))
        .filter(|name| name.len() <= 80)
        .take(limit)
        .map(str::to_owned)
        .collect()
}

fn traits_from_meta(meta: &Value) -> TitleTraits {
    let mut cast = names(meta.get("cast"), 5);
    if cast.is_empty() {
        cast = names(meta.pointer("/app_extras/cast"), 5);
    }
    TitleTraits {
        cast,
        directors: names(meta.get("director"), 2),
        country: text(meta, "country")
            .and_then(|list| list.split(',').next())
            .map(|country| country.trim().to_owned()),
        released: text(meta, "released")
            .and_then(|date| date.get(..10))
            .filter(|date| date.as_bytes()[4] == b'-' && date.is_ascii())
            .map(str::to_owned),
    }
}

pub fn is_imdb_id(id: &str) -> bool {
    id.strip_prefix("tt").is_some_and(|digits| {
        (5..=12).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

fn is_youtube_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str().filter(|text| !text.is_empty())
}

fn facts_from_meta(namespace: &str, mut meta: Value) -> Option<CatalogFacts> {
    let imdb_id = [
        text(&meta, "imdb_id"),
        text(&meta, "id"),
        meta.pointer("/behaviorHints/defaultVideoId")
            .and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    .find(|id| is_imdb_id(id))
    .map(str::to_owned);
    let trailer = ["trailers", "trailerStreams"]
        .iter()
        .filter_map(|key| meta.get(*key)?.as_array())
        .flatten()
        .filter_map(|entry| text(entry, "source").or_else(|| text(entry, "ytId")))
        .find(|id| is_youtube_id(id))
        .map(str::to_owned);
    let age_rating = text(&meta, "ageRating")
        .filter(|rating| rating.len() <= 12)
        .map(str::to_owned);
    // Some catalogs only list the cast in their own extras block.
    if meta.get("cast").is_none_or(Value::is_null) {
        let cast: Vec<Value> = meta
            .pointer("/app_extras/cast")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|person| person.get("name").cloned())
            .collect();
        meta["cast"] = Value::Array(cast);
    }
    let detail: MetaDetail = serde_json::from_value(meta).ok()?;
    Some(CatalogFacts {
        detailed: detail_into_detailed_details(namespace, detail).ok()?,
        imdb_id,
        trailer,
        age_rating,
    })
}

fn shared_id_in_meta(meta: &Value, external_id: &str) -> Option<String> {
    let video = meta
        .get("videos")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|video| text(video, "id") == Some(external_id));
    match video {
        Some(video) => {
            let imdb = text(video, "imdb_id")
                .or_else(|| text(meta, "imdb_id"))
                .filter(|id| is_imdb_id(id))?;
            let season = video.get("imdbSeason")?.as_u64()?;
            let episode = video.get("imdbEpisode")?.as_u64()?;
            Some(format!("{imdb}:{season}:{episode}"))
        }
        None if text(meta, "id") == Some(external_id) => text(meta, "imdb_id")
            .filter(|id| is_imdb_id(id))
            .map(str::to_owned),
        None => None,
    }
}

/// Comparable form of a title: lowercase alphanumerics only.
fn title_key(title: &str) -> String {
    title
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric())
        .collect()
}

fn plain_text(html: &str) -> String {
    let mut output = String::with_capacity(html.len());
    let mut tag = false;
    for c in html.chars() {
        match c {
            '<' => tag = true,
            '>' if tag => tag = false,
            _ if !tag => output.push(c),
            _ => {}
        }
    }
    output
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .trim()
        .to_owned()
}

fn image(value: &Value) -> Option<&Value> {
    let image = value.get("image")?;
    image.get("original").or_else(|| image.get("medium"))
}

/// Convert a guide show into the same record an extension's `meta`
/// response carries, so one mapping and validation path serves both.
fn guide_meta(show: &Value, video_prefix: &str) -> Option<Value> {
    let default_runtime = show
        .get("averageRuntime")
        .or_else(|| show.get("runtime"))
        .and_then(Value::as_u64);
    let videos: Vec<Value> = show
        .pointer("/_embedded/episodes")?
        .as_array()?
        .iter()
        .filter_map(|episode| {
            let season = episode.get("season")?.as_u64()?;
            let number = episode.get("number")?.as_u64()?;
            let title =
                text(episode, "name").map_or_else(|| format!("Episode {number}"), str::to_owned);
            let runtime = episode
                .get("runtime")
                .and_then(Value::as_u64)
                .or(default_runtime);
            Some(json!({
                "id": format!("{video_prefix}:{season}:{number}"),
                "title": title,
                "season": season,
                "episode": number,
                "released": text(episode, "airdate"),
                "overview": text(episode, "summary").map(plain_text),
                "runtime": runtime.map(|minutes| format!("{minutes} min")),
                "thumbnail": episode
                    .pointer("/image/medium")
                    .or_else(|| episode.pointer("/image/original")),
            }))
        })
        .collect();
    let cast: Vec<&Value> = show
        .pointer("/_embedded/cast")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|member| member.pointer("/person/name"))
        .take(12)
        .collect();
    Some(json!({
        "id": video_prefix,
        "type": "series",
        "name": text(show, "name")?,
        "description": text(show, "summary").map(plain_text),
        "poster": image(show),
        "genres": show.get("genres").cloned().unwrap_or_default(),
        "imdbRating": show.pointer("/rating/average"),
        "releaseInfo": text(show, "premiered").and_then(|date| date.get(..4)),
        "runtime": default_runtime.map(|minutes| format!("{minutes} min")),
        "language": text(show, "language"),
        "cast": cast,
        "videos": videos,
    }))
}

/// The one search result that is certainly this title. A near match is
/// refused: playing the wrong show is worse than reporting no episodes.
fn matching_show(results: &Value, title: &str, year: Option<u16>) -> Option<u64> {
    let wanted = title_key(title);
    results
        .as_array()?
        .iter()
        .filter_map(|result| result.get("show"))
        .find(|show| {
            text(show, "name").is_some_and(|name| title_key(name) == wanted)
                && year.is_none_or(|year| {
                    text(show, "premiered")
                        .and_then(|date| date.get(..4)?.parse::<u16>().ok())
                        .is_some_and(|premiered| premiered.abs_diff(year) <= 1)
                })
        })?
        .get("id")?
        .as_u64()
}

impl MetadataService {
    /// Everything the saved catalog responses know about `item`.
    /// Local reads only.
    pub fn catalog_facts(&self, item: &MediaItem) -> Option<CatalogFacts> {
        let id = &item.id.external_id;
        let needle = format!("\"id\":{}", serde_json::to_string(id).ok()?);
        let payloads = self
            .lock_db()
            .ok()?
            .cached_metadata_containing("catalog:v2|", &needle, 2)
            .ok()?;
        payloads.into_iter().find_map(|payload| {
            let (mut payload, _) = unwrap_cached_payload(payload, now_secs());
            let metas = payload.get_mut("metas")?.as_array_mut()?;
            let index = metas
                .iter()
                .position(|meta| text(meta, "id") == Some(id) && text(meta, "name").is_some())?;
            let facts = facts_from_meta(&item.id.provider, metas.swap_remove(index))?;
            (facts.detailed.details.item.kind == item.kind).then_some(facts)
        })
    }

    /// The IMDb form (`tt…:season:episode`, or `tt…` for a movie) of a title
    /// whose own catalog numbers it differently. Read from the details that
    /// were saved for it. Local reads only.
    pub fn shared_video_id(&self, external_id: &str) -> Option<String> {
        let series = external_id
            .rsplit_once(':')
            .map_or(external_id, |(series, _)| series);
        let payloads = {
            let db = self.lock_db().ok()?;
            let find = |id: &str| {
                let needle = format!("\"id\":{}", serde_json::to_string(id).ok()?);
                db.cached_metadata_containing("meta:", &needle, 2).ok()
            };
            let mut found = find(external_id)?;
            if found.is_empty() {
                found = find(series)?;
            }
            found
        };
        payloads.into_iter().find_map(|payload| {
            let (payload, _) = unwrap_cached_payload(payload, now_secs());
            shared_id_in_meta(payload.get("meta").unwrap_or(&payload), external_id)
        })
    }

    /// Traits of every title in the saved catalogs, by catalog ID.
    /// Local reads only, but it parses every saved page: call it off the
    /// interactive path.
    pub fn catalog_traits(&self) -> std::collections::HashMap<String, TitleTraits> {
        let payloads = self
            .lock_db()
            .ok()
            .and_then(|db| {
                db.cached_metadata_containing("catalog:v2|", "\"metas\"", 200)
                    .ok()
            })
            .unwrap_or_default();
        let mut known = std::collections::HashMap::new();
        for payload in payloads {
            let (payload, _) = unwrap_cached_payload(payload, now_secs());
            for meta in payload
                .get("metas")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(id) = text(meta, "id") {
                    known
                        .entry(id.to_owned())
                        .or_insert_with(|| traits_from_meta(meta));
                }
            }
        }
        known
    }

    /// Build a detail result from saved catalog data and store its
    /// episodes, so library and progress screens can use them.
    pub fn catalog_detail(
        &self,
        item: &MediaItem,
        facts: &CatalogFacts,
    ) -> Result<DetailResult, ServiceError> {
        let mut result = self.guide_result(item, facts.detailed.clone(), true, now_secs())?;
        result.addon_id = "catalog".into();
        Ok(result)
    }

    /// Episode list for a series no installed extension can describe.
    pub async fn episode_guide(
        &self,
        item: &MediaItem,
        imdb_id: Option<&str>,
    ) -> Result<DetailResult, ServiceError> {
        let base = Url::parse(GUIDE_BASE).expect("constant URL");
        self.episode_guide_from(&base, item, imdb_id).await
    }

    pub(crate) async fn episode_guide_from(
        &self,
        base: &Url,
        item: &MediaItem,
        imdb_id: Option<&str>,
    ) -> Result<DetailResult, ServiceError> {
        if item.kind != MediaKind::Series {
            return Err(ServiceError::Unsupported(
                "episode guide needs a series".into(),
            ));
        }
        let imdb_id = imdb_id
            .or(Some(item.id.external_id.as_str()))
            .filter(|id| is_imdb_id(id));
        let key = format!(
            "guide:v1|{}",
            sha256_hex(format!("{}|{}", item.id, imdb_id.unwrap_or_default()).as_bytes())
        );
        let flight = self.inflight_gate(&key);
        let _guard = flight.gate.lock().await;
        let now = now_secs();
        let saved = self
            .lock_db()?
            .get_cached_metadata(&key, now)
            .ok()
            .flatten()
            .map(|payload| unwrap_cached_payload(payload, now));
        let map = |payload: &Value| -> Result<DetailedMediaDetails, ServiceError> {
            let detail: MetaDetail = serde_json::from_value(payload.clone())
                .map_err(|_| ServiceError::InvalidResponse("episode guide record".into()))?;
            detail_into_detailed_details(&item.id.provider, detail)
                .map_err(|error| ServiceError::InvalidResponse(error.to_string()))
        };
        if let Some((payload, fresh_until)) = &saved {
            if *fresh_until > now {
                if let Ok(detailed) = map(payload) {
                    return self.guide_result(item, detailed, true, now);
                }
            }
        }
        match self.fetch_guide(base, item, imdb_id).await {
            Ok(payload) => {
                let detailed = map(&payload)?;
                if let Ok(db) = self.lock_db() {
                    let _ = db.put_cached_metadata(
                        &key,
                        &wrap_cached_payload(&payload, expiry(now, GUIDE_FRESH_SECS)),
                        now,
                        expiry(now, GUIDE_KEEP_SECS),
                    );
                }
                self.guide_result(item, detailed, false, now)
            }
            Err(error) => match saved.and_then(|(payload, _)| map(&payload).ok()) {
                Some(detailed) => self.guide_result(item, detailed, true, now),
                None => Err(error),
            },
        }
    }

    pub(crate) async fn guide_json(&self, url: &Url) -> Result<Value, AddonError> {
        let class = match trust_class_for_base(url) {
            TrustClass::ConfirmedLocal => TrustClass::ConfirmedLocal,
            _ => TrustClass::Public,
        };
        let client = self
            .inner
            .client_for_base(url, class)
            .map_err(|error| AddonError::InvalidBaseUrl(error.to_string()))?;
        match fetch_json_with_timeout(&client, url, class, GUIDE_TIMEOUT).await {
            // The public limit is 20 requests per 10 seconds.
            Err(AddonError::HttpStatus(429 | 500..=599)) => {
                tokio::time::sleep(Duration::from_millis(900)).await;
                fetch_json_with_timeout(&client, url, class, GUIDE_TIMEOUT).await
            }
            result => result,
        }
    }

    async fn fetch_guide(
        &self,
        base: &Url,
        item: &MediaItem,
        imdb_id: Option<&str>,
    ) -> Result<Value, ServiceError> {
        let endpoint = |path: &str| {
            base.join(path)
                .map_err(|_| ServiceError::InvalidUrl("episode guide".into()))
        };
        let mut show = None;
        if let Some(imdb) = imdb_id {
            let mut url = endpoint("lookup/shows")?;
            url.query_pairs_mut().append_pair("imdb", imdb);
            show = match self.guide_json(&url).await {
                Ok(value) => value.get("id").and_then(Value::as_u64),
                Err(AddonError::HttpStatus(404)) => None,
                Err(error) => return Err(error.into()),
            };
        }
        if show.is_none() {
            let mut url = endpoint("search/shows")?;
            url.query_pairs_mut().append_pair("q", &item.title);
            show = matching_show(&self.guide_json(&url).await?, &item.title, item.year);
        }
        let show = show.ok_or_else(|| ServiceError::NotFound("episode guide entry".into()))?;
        let mut url = endpoint(&format!("shows/{show}"))?;
        url.query_pairs_mut()
            .append_pair("embed[]", "episodes")
            .append_pair("embed[]", "cast");
        let value = self.guide_json(&url).await?;
        let known = imdb_id.or_else(|| {
            value
                .pointer("/externals/imdb")
                .and_then(Value::as_str)
                .filter(|id| is_imdb_id(id))
        });
        guide_meta(&value, known.unwrap_or(&item.id.external_id))
            .ok_or_else(|| ServiceError::InvalidResponse("episode guide record".into()))
    }

    fn guide_result(
        &self,
        item: &MediaItem,
        mut detailed: DetailedMediaDetails,
        from_cache: bool,
        now: i64,
    ) -> Result<DetailResult, ServiceError> {
        // The catalog's own description, art, and genres stay in front;
        // the guide only fills what the catalog left out.
        let guide_item = std::mem::replace(&mut detailed.details.item, item.clone());
        let known = &mut detailed.details.item;
        known.description = known.description.take().or(guide_item.description);
        known.poster_url = known.poster_url.take().or(guide_item.poster_url);
        known.year = known.year.or(guide_item.year);
        known.rating = known.rating.or(guide_item.rating);
        if known.genres.is_empty() {
            known.genres = guide_item.genres;
        }
        for episode in &mut detailed.details.episodes {
            episode.series_id = item.id.clone();
        }
        let mut numbers: Vec<u32> = detailed
            .details
            .episodes
            .iter()
            .map(|episode| episode.season_number)
            .collect();
        numbers.sort_unstable();
        numbers.dedup();
        let seasons: Vec<Season> = numbers
            .into_iter()
            .map(|number| Season::new(item.id.clone(), number))
            .collect();
        self.persist_details(&item.id, &detailed.details, &seasons, now)?;
        Ok(DetailResult {
            addon_id: EPISODE_GUIDE_ID.into(),
            external_id: item.id.external_id.clone(),
            identity: MediaIdentity::new(item.id.clone(), None),
            details: detailed.details,
            playback: detailed.playback,
            extras: detailed.extras,
            seasons,
            from_cache,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::details::{DetailedDetailResult, StreamPlan};
    use crate::test_support::{FixtureResponse, FixtureServer};
    use lighthouse_core::MediaId;

    fn series(provider: &str, id: &str, title: &str, year: Option<u16>) -> MediaItem {
        let mut item = MediaItem::new(
            MediaId::new(provider, id).unwrap(),
            MediaKind::Series,
            title,
        );
        item.year = year;
        item
    }

    fn show() -> String {
        json!({
            "id": 7, "name": "Fixture Show", "premiered": "2020-01-05",
            "averageRuntime": 42, "externals": {"imdb": "tt7000007"},
            "summary": "<p>A <b>fixture</b> &amp; more.</p>",
            "_embedded": {"episodes": [
                {"season": 1, "number": 1, "name": "One", "airdate": "2020-01-05",
                 "runtime": 50, "summary": "<p>First.</p>",
                 "image": {"medium": "https://example.com/1.jpg"}},
                {"season": 1, "number": null, "name": "Special"},
                {"season": 2, "number": 1, "name": "", "airdate": "2090-01-01"}
            ]}
        })
        .to_string()
    }

    fn service() -> MetadataService {
        MetadataService::new(lighthouse_db::Database::open_in_memory().unwrap()).unwrap()
    }

    #[test]
    fn episodes_numbered_by_another_catalog_have_an_imdb_form() {
        let meta = json!({"id": "kitsu:7", "imdb_id": "tt7000007", "videos": [
            {"id": "kitsu:7:13", "imdbSeason": 2, "imdbEpisode": 1},
            {"id": "kitsu:7:14"}
        ]});
        let shared = |id| shared_id_in_meta(&meta, id);
        assert_eq!(shared("kitsu:7:13").as_deref(), Some("tt7000007:2:1"));
        assert_eq!(shared("kitsu:7").as_deref(), Some("tt7000007"));
        // Never a guess: the wrong episode's subtitles are worse than none.
        assert_eq!(shared("kitsu:7:14"), None);
        assert_eq!(shared("kitsu:7:99"), None);
    }

    #[tokio::test]
    async fn guide_gives_imdb_episode_ids_and_is_cached() {
        let server = FixtureServer::start().await;
        server.set_route(
            "/lookup/shows?imdb=tt7000007",
            FixtureResponse::json(show()),
        );
        server.set_route(
            "/shows/7?embed%5B%5D=episodes&embed%5B%5D=cast",
            FixtureResponse::json(show()),
        );
        let service = service();
        let item = series("imdb", "tt7000007", "Fixture Show", Some(2020));
        let base = Url::parse(&server.url("/")).unwrap();
        let result = service
            .episode_guide_from(&base, &item, None)
            .await
            .unwrap();
        assert_eq!(result.details.episodes.len(), 2);
        assert_eq!(result.details.episodes[0].runtime_secs, Some(50 * 60));
        assert_eq!(
            result.details.item.description.as_deref(),
            Some("A fixture & more.")
        );
        let detail = DetailedDetailResult::from_detail_result(result);
        let target = detail
            .episode_play_target_at(1, 1, Some("2026-01-01"))
            .unwrap();
        let StreamPlan::Query(request) = target.stream_plan(None) else {
            panic!("expected a stream query");
        };
        assert_eq!(request.external_id, "tt7000007:1:1");
        assert!(detail
            .episode_play_target_at(2, 1, Some("2026-01-01"))
            .is_none());

        server.set_route("/lookup/shows?imdb=tt7000007", FixtureResponse::status(500));
        assert!(
            service
                .episode_guide_from(&base, &item, None)
                .await
                .unwrap()
                .from_cache
        );
    }

    #[test]
    fn title_search_refuses_other_years_and_near_matches() {
        let results = json!([
            {"show": {"id": 1, "name": "The Office", "premiered": "2001-07-09"}},
            {"show": {"id": 2, "name": "The Office", "premiered": "2005-03-24"}},
        ]);
        assert_eq!(matching_show(&results, "The Office!", Some(2005)), Some(2));
        assert_eq!(matching_show(&results, "The Office", Some(2015)), None);
        assert_eq!(matching_show(&results, "Office", Some(2005)), None);
    }

    #[test]
    fn catalog_records_supply_cast_trailer_and_imdb_id() {
        let service = service();
        let payload = json!({"metas": [{
            "id": "tmdb:42", "type": "movie", "name": "Fixture Film",
            "imdb_id": "tt4200042", "runtime": "2h9min", "cast": null,
            "app_extras": {"cast": [{"name": "Sample Person"}]},
            "trailers": [{"source": "abcdefghijk", "type": "Trailer"}],
            "behaviorHints": {"defaultVideoId": "tt4200042"}
        }]});
        service
            .lock_db()
            .unwrap()
            .put_cached_metadata(
                "catalog:v2|x",
                &wrap_cached_payload(&payload, 1),
                1,
                i64::MAX,
            )
            .unwrap();
        let item = MediaItem::new(
            MediaId::new("tmdb-addon", "tmdb:42").unwrap(),
            MediaKind::Movie,
            "Fixture Film",
        );
        let facts = service.catalog_facts(&item).unwrap();
        assert_eq!(facts.imdb_id.as_deref(), Some("tt4200042"));
        assert_eq!(facts.trailer.as_deref(), Some("abcdefghijk"));
        assert_eq!(facts.detailed.extras.cast, ["Sample Person"]);
        assert_eq!(facts.detailed.extras.runtime_secs, Some(129 * 60));
        assert_eq!(facts.detailed.playback.play_target_id(), Some("tt4200042"));
    }
}
