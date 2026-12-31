//! Official web APIs, spoken to directly.
//!
//! TMDB and OpenSubtitles.com publish documented APIs that need a key.
//! Each appears to the rest of the app as an ordinary extension whose
//! address is the API itself: requests for that address are answered here
//! by calling the API and translating its reply. Caching, request sharing,
//! health, paging and stale copies therefore work as for any extension.
//!
//! No key is compiled in. An [`Access`] comes from the viewer (their own
//! key) or from a gateway: a small server of the publisher that adds the
//! key on its side and otherwise passes requests through unchanged.

use std::sync::RwLock;
use std::time::Duration;

use lighthouse_addon::{fetch_api_json, AddonClient, AddonError, TrustClass};
use serde_json::{json, Value};
use url::Url;

use crate::is_imdb_id;

/// The same ID as the community extension it takes over from, so that
/// saved titles, shelves and history carry on.
pub const TMDB_ID: &str = "tmdb-addon";
pub const TMDB_API: &str = "https://api.themoviedb.org/3";
pub const OPENSUBTITLES_ID: &str = "com.opensubtitles.api";
pub const OPENSUBTITLES_API: &str = "https://api.opensubtitles.com/api/v1";

const TIMEOUT: Duration = Duration::from_secs(8);
const IMAGES: &str = "https://image.tmdb.org/t/p/";
const PER_PAGE: u32 = 20;
/// TMDB allows this many extra records in one request.
const APPENDED: usize = 20;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Api {
    Tmdb,
    OpenSubtitles,
}

/// Where an API is reached, and what opens it.
#[derive(Clone)]
pub struct Access {
    pub base: Url,
    /// `None` when a gateway adds the key itself.
    pub key: Option<String>,
}

impl std::fmt::Debug for Access {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Access")
            .field("host", &self.base.host_str())
            .field("key", &self.key.as_ref().map(|_| "…"))
            .finish()
    }
}

static TMDB: RwLock<Option<Access>> = RwLock::new(None);
static OPENSUBTITLES: RwLock<Option<Access>> = RwLock::new(None);
/// Subtitle languages worth a place in the 50 results of one search.
static LANGUAGES: RwLock<Vec<String>> = RwLock::new(Vec::new());

fn slot(api: Api) -> &'static RwLock<Option<Access>> {
    match api {
        Api::Tmdb => &TMDB,
        Api::OpenSubtitles => &OPENSUBTITLES,
    }
}

pub fn configure(api: Api, access: Option<Access>) {
    *slot(api).write().unwrap_or_else(|e| e.into_inner()) = access;
}

pub fn access(api: Api) -> Option<Access> {
    slot(api).read().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn set_subtitle_languages(languages: Vec<String>) {
    *LANGUAGES.write().unwrap_or_else(|e| e.into_inner()) = languages;
}

/// The path below `base`, when `url` belongs to it.
fn below<'a>(url: &'a Url, base: &Url) -> Option<&'a str> {
    (url.origin() == base.origin())
        .then(|| {
            url.path()
                .strip_prefix(base.path().trim_end_matches('/'))?
                .strip_prefix('/')
        })
        .flatten()
}

/// Answer an extension request that is addressed to one of the APIs.
/// `None` for every other address.
pub(crate) async fn answer(
    client: &AddonClient,
    url: &Url,
    class: TrustClass,
) -> Option<Result<Value, AddonError>> {
    for api in [Api::Tmdb, Api::OpenSubtitles] {
        let known = match api {
            Api::Tmdb => TMDB_API,
            Api::OpenSubtitles => OPENSUBTITLES_API,
        };
        let access = access(api);
        let path = access
            .as_ref()
            .and_then(|access| below(url, &access.base))
            .or_else(|| below(url, &Url::parse(known).ok()?));
        let Some(path) = path else { continue };
        let parts: Vec<String> = path
            .trim_end_matches(".json")
            .split('/')
            .enumerate()
            // The fourth part holds `name=value` pairs, decoded one by one.
            .map(|(place, part)| {
                if place < 3 {
                    plain(part)
                } else {
                    part.to_owned()
                }
            })
            .collect();
        let Some(access) = access else {
            // Installed once, but its key has been taken away.
            return Some(Err(AddonError::HttpStatus(401)));
        };
        let caller = Caller {
            client,
            class,
            access,
            api,
        };
        return Some(match api {
            Api::Tmdb => caller.tmdb(&parts).await,
            Api::OpenSubtitles => caller.opensubtitles(&parts).await,
        });
    }
    None
}

struct Caller<'a> {
    client: &'a AddonClient,
    class: TrustClass,
    access: Access,
    api: Api,
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str().filter(|text| !text.is_empty())
}

fn list<'a>(value: &'a Value, path: &str) -> impl Iterator<Item = &'a Value> {
    value
        .pointer(path)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn plain(part: &str) -> String {
    percent_encoding::percent_decode_str(part)
        .decode_utf8_lossy()
        .into_owned()
}

fn extra(extras: &str, name: &str) -> Option<String> {
    extras
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| plain(value))
        .filter(|value| !value.is_empty())
}

fn not_found<T>() -> Result<T, AddonError> {
    Err(AddonError::HttpStatus(404))
}

impl Caller<'_> {
    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, AddonError> {
        self.call(path, query, None).await
    }

    async fn call(
        &self,
        path: &str,
        query: &[(&str, &str)],
        body: Option<String>,
    ) -> Result<Value, AddonError> {
        let mut url = self.access.base.clone();
        url.set_path(&format!("{}/{path}", url.path().trim_end_matches('/')));
        let mut headers = Vec::new();
        let bearer;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.extend_pairs(query);
            match (&self.access.key, self.api) {
                (Some(key), Api::OpenSubtitles) => headers.push(("api-key", key.as_str())),
                // The long read token goes in a header, the short key does not.
                (Some(key), Api::Tmdb) if key.len() > 40 => {
                    bearer = format!("Bearer {key}");
                    headers.push(("authorization", bearer.as_str()));
                }
                (Some(key), Api::Tmdb) => {
                    pairs.append_pair("api_key", key);
                }
                (None, _) => {}
            }
        }
        if url.query() == Some("") {
            url.set_query(None);
        }
        fetch_api_json(self.client, &url, self.class, TIMEOUT, &headers, body).await
    }

    // ---- TMDB ------------------------------------------------------------

    async fn tmdb(&self, parts: &[String]) -> Result<Value, AddonError> {
        let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
        match parts.as_slice() {
            ["manifest"] => {
                // Fails with 401 when the key is not valid.
                self.get("configuration", &[]).await?;
                Ok(tmdb_manifest())
            }
            ["catalog", kind @ ("movie" | "series"), id] => self.catalog(kind, id, "").await,
            ["catalog", kind @ ("movie" | "series"), id, extras] => {
                self.catalog(kind, id, extras).await
            }
            ["meta", kind @ ("movie" | "series"), id] => self.meta(kind, id).await,
            _ => not_found(),
        }
    }

    async fn catalog(&self, kind: &str, id: &str, extras: &str) -> Result<Value, AddonError> {
        let own = if kind == "movie" { "movie" } else { "tv" };
        let skip = extra(extras, "skip")
            .and_then(|skip| skip.parse::<u32>().ok())
            .unwrap_or(0);
        let page = (skip / PER_PAGE + 1).min(500).to_string();
        let search = extra(extras, "search");
        let genre = extra(extras, "genre").and_then(|name| {
            GENRES
                .iter()
                .find(|(_, label)| label.eq_ignore_ascii_case(&name))
                .map(|(id, _)| id.to_string())
        });
        let today = chrono::Utc::now().date_naive().to_string();
        let mut query = vec![
            ("language", "en-US"),
            ("page", page.as_str()),
            ("include_adult", "false"),
        ];
        let date = if own == "movie" {
            "primary_release_date"
        } else {
            "first_air_date"
        };
        let (until, from, newest) = (
            format!("{date}.lte"),
            format!("{date}.gte"),
            format!("{date}.desc"),
        );
        let path = match (id, &search) {
            (_, Some(term)) => {
                query.push(("query", term));
                format!("search/{own}")
            }
            ("tmdb.trending", None) if genre.is_none() => format!("trending/{own}/week"),
            ("tmdb.upcoming", None) => {
                query.push((&from, &today));
                query.push(("sort_by", "popularity.desc"));
                format!("discover/{own}")
            }
            ("tmdb.top" | "tmdb.trending", None) => {
                query.push(("sort_by", "popularity.desc"));
                query.push((&until, &today));
                format!("discover/{own}")
            }
            ("tmdb.top_rated", None) => {
                query.push(("sort_by", "vote_average.desc"));
                query.push(("vote_count.gte", "400"));
                format!("discover/{own}")
            }
            ("tmdb.newest", None) => {
                query.push(("sort_by", &newest));
                query.push((&until, &today));
                // Leaves out entries nobody has seen yet.
                query.push(("vote_count.gte", "10"));
                format!("discover/{own}")
            }
            _ => return not_found(),
        };
        if let Some(genre) = &genre {
            query.push(("with_genres", genre));
        }
        let found = self.get(&path, &query).await?;
        let metas: Vec<Value> = list(&found, "/results")
            .filter_map(|title| tmdb_preview(title, kind))
            .collect();
        Ok(json!({ "metas": metas }))
    }

    async fn meta(&self, kind: &str, id: &str) -> Result<Value, AddonError> {
        let own = if kind == "movie" { "movie" } else { "tv" };
        let number = if let Some(number) = id.strip_prefix("tmdb:") {
            // Shows saved from the TMDB extension have no "tv:".
            number
                .strip_prefix("tv:")
                .unwrap_or(number)
                .parse::<u64>()
                .ok()
        } else if is_imdb_id(id) {
            let found = self
                .get(&format!("find/{id}"), &[("external_source", "imdb_id")])
                .await?;
            found
                .pointer(&format!("/{own}_results/0/id"))
                .and_then(Value::as_u64)
        } else {
            None
        };
        let Some(number) = number else {
            return not_found();
        };
        let parts = if own == "movie" {
            "credits,external_ids,videos,images,release_dates,alternative_titles"
        } else {
            "aggregate_credits,external_ids,videos,images,content_ratings,alternative_titles"
        };
        let title = self
            .get(
                &format!("{own}/{number}"),
                &[
                    ("language", "en-US"),
                    ("append_to_response", parts),
                    ("include_image_language", "en,null"),
                ],
            )
            .await?;
        let mut meta = tmdb_meta(&title, kind, id).ok_or(AddonError::HttpStatus(404))?;
        if own == "tv" {
            let seasons: Vec<u64> = list(&title, "/seasons")
                .filter_map(|season| season.get("season_number")?.as_u64())
                .collect();
            let mut videos = Vec::new();
            for group in seasons.chunks(APPENDED) {
                let wanted: Vec<String> = group.iter().map(|n| format!("season/{n}")).collect();
                let answer = self
                    .get(
                        &format!("tv/{number}"),
                        &[
                            ("language", "en-US"),
                            ("append_to_response", &wanted.join(",")),
                        ],
                    )
                    .await?;
                for key in &wanted {
                    if let Some(season) = answer.get(key.as_str()) {
                        videos.extend(tmdb_episodes(season, &meta));
                    }
                }
            }
            meta["videos"] = Value::Array(videos);
        }
        Ok(json!({ "meta": meta }))
    }

    // ---- OpenSubtitles.com ----------------------------------------------

    async fn opensubtitles(&self, parts: &[String]) -> Result<Value, AddonError> {
        let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
        match parts.as_slice() {
            ["manifest"] => {
                // The lists under `infos` and saved searches answer
                // without a valid key; this one does not.
                self.get("discover/popular", &[]).await?;
                Ok(json!({
                    "id": OPENSUBTITLES_ID, "name": "OpenSubtitles.com",
                    "version": env!("CARGO_PKG_VERSION"),
                    "description": "Subtitles provided by OpenSubtitles.com",
                    "types": ["movie", "series"], "idPrefixes": ["tt"],
                    "resources": ["subtitles"], "catalogs": []
                }))
            }
            ["subtitles", _, id] => self.subtitles(id, "").await,
            ["subtitles", _, id, extras] => self.subtitles(id, extras).await,
            _ => not_found(),
        }
    }

    async fn subtitles(&self, id: &str, extras: &str) -> Result<Value, AddonError> {
        let mut parts = id.split(':');
        let title = parts
            .next()
            .filter(|id| is_imdb_id(id))
            .map(|id| id.trim_start_matches("tt").trim_start_matches('0'));
        let Some(title) = title else {
            return not_found();
        };
        let languages = {
            let known = LANGUAGES.read().unwrap_or_else(|e| e.into_inner());
            let mut wanted: Vec<&str> = known.iter().map(String::as_str).collect();
            wanted.extend(["ar", "en"]);
            wanted.sort_unstable();
            wanted.dedup();
            wanted.join(",")
        };
        // Alphabetical, as the API asks for.
        let mut query = Vec::new();
        let episode = parts.next().zip(parts.next());
        if let Some((_, number)) = episode {
            query.push(("episode_number", number));
        } else {
            query.push(("imdb_id", title));
        }
        query.push(("languages", languages.as_str()));
        let hash = extra(extras, "videoHash").filter(|hash| hash.len() == 16);
        if let Some(hash) = &hash {
            query.push(("moviehash", hash));
        }
        if let Some((season, _)) = episode {
            query.push(("parent_imdb_id", title));
            query.push(("season_number", season));
        }
        let found = self.get("subtitles", &query).await?;
        let subtitles: Vec<Value> = list(&found, "/data")
            .filter_map(|entry| subtitle(entry, &self.access.base))
            .collect();
        Ok(json!({ "subtitles": subtitles }))
    }
}

/// A subtitle whose address is worked out only if the viewer needs it:
/// every download counts against a small daily allowance.
fn subtitle(entry: &Value, base: &Url) -> Option<Value> {
    let facts = entry.get("attributes")?;
    let file = facts.pointer("/files/0")?;
    let id = file.get("file_id")?.as_u64()?;
    let flag = |name: &str| facts.get(name).and_then(Value::as_bool) == Some(true);
    if flag("ai_translated") || flag("machine_translated") {
        return None;
    }
    let mut url = base.clone();
    url.set_path(&format!(
        "{}/{DOWNLOAD}{id}",
        url.path().trim_end_matches('/')
    ));
    let fps = facts
        .get("fps")
        .and_then(Value::as_f64)
        .filter(|fps| (10.0..=120.0).contains(fps))
        .map(|fps| (fps * 1_000.0).round() as u64);
    Some(json!({
        "id": id.to_string(), "url": url.as_str(), "lang": text(facts, "language")?,
        "movieReleaseName": text(facts, "release"), "subtitleFileName": text(file, "file_name"),
        "fpsMilli": fps, "label": flag("hearing_impaired").then_some("SDH"),
    }))
}

const DOWNLOAD: &str = "lighthouse-file/";

/// The real address of a subtitle listed by OpenSubtitles.com. `None` when
/// `url` is an ordinary address already.
pub async fn subtitle_address(url: &Url) -> Option<Result<Url, AddonError>> {
    let access = access(Api::OpenSubtitles)?;
    let id = below(url, &access.base)?.strip_prefix(DOWNLOAD)?.to_owned();
    let class = lighthouse_addon::trust_class_for_base(&access.base);
    Some(
        async {
            let id: u64 = id.parse().map_err(|_| AddonError::HttpStatus(404))?;
            let client = lighthouse_addon::build_client_for_base(&access.base, class)?;
            let caller = Caller {
                client: &client,
                class,
                access,
                api: Api::OpenSubtitles,
            };
            let body = json!({ "file_id": id, "sub_format": "srt" }).to_string();
            let answer = caller.call("download", &[], Some(body)).await?;
            text(&answer, "link")
                .and_then(|link| Url::parse(link).ok())
                .ok_or(AddonError::HttpStatus(406))
        }
        .await,
    )
}

// ---- TMDB records ---------------------------------------------------------

const GENRES: &[(u32, &str)] = &[
    (28, "Action"),
    (12, "Adventure"),
    (16, "Animation"),
    (35, "Comedy"),
    (80, "Crime"),
    (99, "Documentary"),
    (18, "Drama"),
    (10751, "Family"),
    (14, "Fantasy"),
    (36, "History"),
    (27, "Horror"),
    (10402, "Music"),
    (9648, "Mystery"),
    (10749, "Romance"),
    (878, "Science Fiction"),
    (53, "Thriller"),
    (10752, "War"),
    (37, "Western"),
    (10759, "Action & Adventure"),
    (10762, "Kids"),
    (10764, "Reality"),
    (10765, "Sci-Fi & Fantasy"),
    (10766, "Soap"),
    (10767, "Talk"),
    (10768, "War & Politics"),
];

fn tmdb_manifest() -> Value {
    let paged = json!([{ "name": "genre", "options": GENRES.iter().map(|(_, name)| name).collect::<Vec<_>>() },
        { "name": "skip" }]);
    let catalogs: Vec<Value> = ["movie", "series"]
        .into_iter()
        .flat_map(|kind| {
            [
                ("tmdb.top", "Popular"),
                ("tmdb.trending", "Trending"),
                ("tmdb.top_rated", "Top Rated"),
                ("tmdb.newest", "New Releases"),
                ("tmdb.upcoming", "Upcoming"),
            ]
            .into_iter()
            .filter(move |(id, _)| kind == "movie" || *id != "tmdb.upcoming")
            .map(|(id, name)| json!({ "type": kind, "id": id, "name": name, "extra": paged }))
            .chain(
                [json!({ "type": kind, "id": "tmdb.search", "name": "Search",
                "extra": [{ "name": "search", "isRequired": true }, { "name": "skip" }] })],
            )
            .collect::<Vec<_>>()
        })
        .collect();
    json!({
        "id": TMDB_ID, "name": "TMDB", "version": env!("CARGO_PKG_VERSION"),
        "description": "This application uses TMDB and the TMDB APIs but is not endorsed, certified, or otherwise approved by TMDB.",
        "types": ["movie", "series"], "resources": ["catalog", "meta"],
        "idPrefixes": ["tmdb:", "tt"], "catalogs": catalogs
    })
}

fn picture(title: &Value, key: &str, size: &str) -> Option<String> {
    Some(format!("{IMAGES}{size}{}", text(title, key)?))
}

fn tmdb_preview(title: &Value, kind: &str) -> Option<Value> {
    let id = title.get("id")?.as_u64()?;
    let name = text(title, "title").or_else(|| text(title, "name"))?;
    let date = text(title, "release_date").or_else(|| text(title, "first_air_date"));
    let mut genres: Vec<&str> = list(title, "/genre_ids")
        .filter_map(Value::as_u64)
        .chain(list(title, "/genres").filter_map(|genre| genre.get("id")?.as_u64()))
        .filter_map(|id| GENRES.iter().find(|(known, _)| u64::from(*known) == id))
        .map(|(_, name)| *name)
        .collect();
    let language = text(title, "original_language");
    if language == Some("ja") && genres.contains(&"Animation") {
        genres.push("Anime");
    }
    // An average of a handful of votes says nothing.
    let rating = title
        .get("vote_average")
        .and_then(Value::as_f64)
        .filter(|_| {
            title
                .get("vote_count")
                .and_then(Value::as_u64)
                .is_some_and(|votes| votes >= 10)
        });
    let original = text(title, "original_title").or_else(|| text(title, "original_name"));
    // TMDB counts films and shows separately, so a film and a show may
    // have the same number. The library tells titles apart by id alone.
    let id = if kind == "movie" {
        format!("tmdb:{id}")
    } else {
        format!("tmdb:tv:{id}")
    };
    Some(json!({
        "id": id, "type": kind, "name": name,
        "poster": picture(title, "poster_path", "w500"),
        "background": picture(title, "backdrop_path", "original"),
        "description": text(title, "overview"),
        "releaseInfo": date.and_then(|date| date.get(..4)),
        "released": date.map(|date| format!("{date}T00:00:00.000Z")),
        "imdbRating": rating.map(|rating| format!("{rating:.1}")),
        "genres": genres,
        "language": language,
        "aliases": original.filter(|original| *original != name).into_iter().collect::<Vec<_>>(),
        "originalTitle": original,
        "popularity": title.get("popularity"),
        "voteCount": title.get("vote_count"),
    }))
}

fn tmdb_meta(title: &Value, kind: &str, id: &str) -> Option<Value> {
    let mut meta = tmdb_preview(title, kind)?;
    meta["id"] = json!(id);
    let imdb = title
        .pointer("/external_ids/imdb_id")
        .and_then(Value::as_str)
        .filter(|id| is_imdb_id(id));
    meta["imdb_id"] = json!(imdb);
    let people = if kind == "movie" {
        "/credits/cast"
    } else {
        "/aggregate_credits/cast"
    };
    meta["cast"] = list(title, people)
        .filter_map(|person| text(person, "name"))
        .take(12)
        .collect();
    let creators = |path: &str, job: Option<&str>| -> Vec<String> {
        list(title, path)
            .filter(|person| job.is_none() || text(person, "job") == job)
            .filter_map(|person| text(person, "name").map(str::to_owned))
            .take(3)
            .collect()
    };
    meta["director"] = json!(if kind == "movie" {
        creators("/credits/crew", Some("Director"))
    } else {
        creators("/created_by", None)
    });
    let runtime = title
        .get("runtime")
        .or_else(|| title.pointer("/episode_run_time/0"))
        .and_then(Value::as_u64)
        .filter(|minutes| *minutes > 0);
    meta["runtime"] = json!(runtime.map(|minutes| format!("{minutes} min")));
    meta["country"] = json!(title
        .pointer("/production_countries/0/name")
        .or_else(|| title.pointer("/origin_country/0"))
        .and_then(Value::as_str));
    meta["logo"] = json!(list(title, "/images/logos")
        .filter(|logo| !text(logo, "file_path").is_some_and(|path| path.ends_with(".svg")))
        .find_map(|logo| picture(logo, "file_path", "w500")));
    let trailers: Vec<Value> = ["Trailer", "Teaser"]
        .iter()
        .flat_map(|wanted| {
            list(title, "/videos/results").filter(move |video| {
                text(video, "site") == Some("YouTube") && text(video, "type") == Some(*wanted)
            })
        })
        .filter_map(|video| {
            Some(json!({ "title": text(video, "name")?, "ytId": text(video, "key")? }))
        })
        .take(3)
        .collect();
    meta["trailerStreams"] = json!(trailers);
    let certificate = if kind == "movie" {
        list(title, "/release_dates/results")
            .find(|country| text(country, "iso_3166_1") == Some("US"))
            .and_then(|country| {
                list(country, "/release_dates").find_map(|release| text(release, "certification"))
            })
    } else {
        list(title, "/content_ratings/results")
            .find(|country| text(country, "iso_3166_1") == Some("US"))
            .and_then(|country| text(country, "rating"))
    };
    meta["ageRating"] = json!(certificate);
    let mut names: Vec<Value> = meta["aliases"].as_array().cloned().unwrap_or_default();
    names.extend(
        list(title, "/alternative_titles/titles")
            .chain(list(title, "/alternative_titles/results"))
            .filter_map(|name| name.get("title").cloned())
            .take(20),
    );
    meta["aliases"] = Value::Array(names);
    if kind == "movie" {
        meta["behaviorHints"] = json!({ "defaultVideoId": imdb.unwrap_or(id) });
    }
    Some(meta)
}

fn tmdb_episodes(season: &Value, meta: &Value) -> Vec<Value> {
    let prefix = text(meta, "imdb_id")
        .or_else(|| text(meta, "id"))
        .unwrap_or_default();
    list(season, "/episodes")
        .filter_map(|episode| {
            let number = episode.get("season_number")?.as_u64()?;
            let place = episode.get("episode_number")?.as_u64()?;
            let runtime = episode.get("runtime").and_then(Value::as_u64);
            Some(json!({
                "id": format!("{prefix}:{number}:{place}"),
                "title": text(episode, "name").map_or_else(|| format!("Episode {place}"), str::to_owned),
                "season": number, "episode": place,
                "released": text(episode, "air_date").map(|date| format!("{date}T00:00:00.000Z")),
                "overview": text(episode, "overview"),
                "runtime": runtime.map(|minutes| format!("{minutes} min")),
                "thumbnail": picture(episode, "still_path", "w500"),
            }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{CatalogQuery, MetadataService};
    use crate::streams::SubtitleRequest;
    use crate::test_support::{FixtureResponse, FixtureServer};
    use lighthouse_core::MediaKind;
    use lighthouse_db::Database;

    /// One test, because the two accesses belong to the whole program.
    #[tokio::test]
    async fn official_apis_behave_like_extensions() {
        let numbered = json!({ "id": 603, "title": "A", "name": "A" });
        for (kind, id) in [("movie", "tmdb:603"), ("series", "tmdb:tv:603")] {
            assert_eq!(tmdb_preview(&numbered, kind).unwrap()["id"], id);
        }
        let server = FixtureServer::start().await;
        let film = r#"{"id":603,"title":"The Matrix","original_title":"The Matrix","original_language":"en",
            "poster_path":"/p.jpg","backdrop_path":"/b.jpg","overview":"A hacker.","release_date":"1999-03-31",
            "vote_average":8.2,"vote_count":26000,"genre_ids":[28,878]"#;
        server.set_route("/3/configuration?api_key=k", FixtureResponse::json("{}"));
        let page = format!(r#"{{"page":1,"results":[{film}}}]}}"#);
        server.set_route("/3/discover/movie?", FixtureResponse::json(page.clone()));
        server.set_route("/3/trending/movie/week?", FixtureResponse::json(page));
        for path in ["/3/discover/tv?", "/3/trending/tv/week?"] {
            server.set_route(path, FixtureResponse::json(r#"{"results":[]}"#));
        }
        server.set_route(
            "/3/movie/603?",
            FixtureResponse::json(format!(
                r#"{film},"runtime":136,"external_ids":{{"imdb_id":"tt0133093"}},
                "images":{{"logos":[{{"file_path":"/l.png"}}]}},
                "videos":{{"results":[{{"site":"YouTube","type":"Trailer","name":"T","key":"vKQi3bBA1y8"}}]}},
                "credits":{{"cast":[{{"name":"Keanu Reeves"}}],"crew":[]}}}}"#
            )),
        );
        let base = Url::parse(&server.url("/3")).unwrap();
        let access = |key: Option<&str>| Access {
            base: base.clone(),
            key: key.map(str::to_owned),
        };
        configure(Api::Tmdb, Some(access(Some("k"))));
        let svc = MetadataService::new(Database::open_in_memory().unwrap()).unwrap();
        let info = svc.install_extension(base.as_str()).await.unwrap();
        assert_eq!(info.id(), TMDB_ID);
        let mut query = CatalogQuery::browse();
        query.kind = Some(MediaKind::Movie);
        let page = svc.catalogs(&query).await.unwrap();
        assert_eq!(page.rows.len(), 5);
        let entry = &page.rows[0].entries[0];
        assert_eq!(entry.item.id.external_id, "tmdb:603");
        assert_eq!(entry.item.rating, Some(8.2));
        assert_eq!(page.rows[0].next_skip, Some(1));
        let detail = svc.details(entry).await.unwrap();
        assert_eq!(detail.details.item.title, "The Matrix");
        assert_eq!(
            svc.shared_video_id("tmdb:603").as_deref(),
            Some("tt0133093")
        );

        // Without a key nothing is asked, and nothing breaks.
        configure(Api::Tmdb, None);
        let id = entry.item.id.external_id.clone();
        assert!(svc
            .details_by_id(TMDB_ID, MediaKind::Movie, &id)
            .await
            .is_ok());

        server.set_route(
            "/3/discover/popular",
            FixtureResponse::json(r#"{"data":[]}"#),
        );
        server.set_route(
            "/3/subtitles?",
            FixtureResponse::json(
                r#"{"data":[{"attributes":{"language":"ar","release":"Film.1080p","fps":23.976,
                "files":[{"file_id":42,"file_name":"film.srt"}]}},
                {"attributes":{"language":"ar","ai_translated":true,"files":[{"file_id":43}]}}]}"#,
            ),
        );
        configure(Api::Tmdb, None);
        configure(Api::OpenSubtitles, Some(access(Some("key"))));
        svc.set_extension_enabled(TMDB_ID, false).unwrap();
        svc.install_extension(base.as_str()).await.unwrap();
        let request = SubtitleRequest::new(MediaKind::Episode, "tt0944947:2:3");
        let found = svc.subtitles(&request).await.unwrap();
        assert_eq!(found.subtitles.len(), 1, "{:?}", found.outcomes);
        assert_eq!(found.subtitles[0].lang, "ar");
        assert_eq!(found.subtitles[0].fps_milli, Some(23_976));
        assert!(found.subtitles[0]
            .url
            .path()
            .ends_with("/lighthouse-file/42"));
        let asked = server.request_paths();
        assert!(
            asked.iter().any(|path| path
                == "/3/subtitles?episode_number=3&languages=ar%2Cen&parent_imdb_id=944947&season_number=2"),
            "{asked:?}"
        );
        configure(Api::OpenSubtitles, None);
    }
}
