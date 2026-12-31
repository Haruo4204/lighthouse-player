//! Recorded-shape regression tests for the guided first-launch
//! providers (TMDB addon, Streaming Catalogs, Anime Kitsu).
//!
//! Shapes were observed live on 2026-12-28 (see
//! `docs/audit/evidence/firstlaunch-real-providers.md`); every
//! title, ID and URL below is invented. The point is the wire
//! shape, not the content: unknown top-level keys (`query`,
//! `favicon`, `stremioAddonsConfig`, catalog `pageSize`), null
//! artwork/rating fields, `genre` beside `genres`, rich preview
//! fields a catalog-only addon sends, `anime` catalogs carrying
//! movie+series items with empty preview genres, a required
//! nonstandard extra that must never be queried, and a search
//! fan-out where one catalog answers 504 while the other
//! succeeds (partial search, not a failed screen).
//!
//! Each shape runs through the real service paths on loopback:
//! install (manifest), targeted browse, search, details (meta).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use lighthouse_db::Database;
use lighthouse_metadata::{CatalogKey, CatalogQuery, MetadataService};

struct Fixture {
    base: String,
    hits: Arc<Mutex<Vec<String>>>,
}

impl Fixture {
    fn start(routes: HashMap<&'static str, (u16, &'static str)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let routes = Arc::new(routes);
        let hits = Arc::new(Mutex::new(Vec::new()));
        let hits_thread = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut socket) = stream else { continue };
                let routes = routes.clone();
                let hits = hits_thread.clone();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    let n = socket.read(&mut buf).unwrap_or(0);
                    let text = String::from_utf8_lossy(&buf[..n]);
                    let path = text
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_owned();
                    hits.lock().unwrap().push(path.clone());
                    let (status, body) = routes.get(path.as_str()).copied().unwrap_or((404, "{}"));
                    let head = format!(
                        "HTTP/1.1 {status} Fixture\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes());
                    let _ = socket.write_all(body.as_bytes());
                });
            }
        });
        Self {
            base: format!("http://{addr}"),
            hits,
        }
    }

    fn hits_containing(&self, needle: &str) -> usize {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.contains(needle))
            .count()
    }
}

fn service() -> MetadataService {
    MetadataService::new(Database::open_in_memory().unwrap()).unwrap()
}

#[tokio::test]
async fn tmdb_shaped_provider_browse_search_partial_and_meta() {
    let fixture = Fixture::start(HashMap::from([
        (
            "/manifest.json",
            (
                200,
                r#"{"id":"org.example.tmdb-shaped","version":"3.1.7",
                    "name":"TMDB Shaped Fixture","favicon":"https://example.invalid/f.ico",
                    "stremioAddonsConfig":{"issuer":"https://example.invalid"},
                    "resources":["catalog","meta"],"types":["movie","series"],
                    "idPrefixes":["tmdb:"],
                    "behaviorHints":{"configurable":true,"configurationRequired":false},
                    "catalogs":[
                      {"type":"movie","id":"tmdb.trending","name":"Trending","pageSize":20,
                       "extra":[{"name":"genre","options":["Day","Week"]},{"name":"skip"}]},
                      {"type":"movie","id":"tmdb.search","name":"Search",
                       "extra":[{"name":"search","isRequired":true}]},
                      {"type":"series","id":"tmdb.search","name":"Search",
                       "extra":[{"name":"search","isRequired":true}]}
                    ]}"#,
            ),
        ),
        (
            "/catalog/movie/tmdb.trending.json",
            (
                200,
                r#"{"metas":[
                  {"id":"tmdb:101","type":"movie","name":"Fixture Trending Film",
                   "poster":"https://example.invalid/p.jpg","background":"https://example.invalid/b.jpg",
                   "logo":null,"description":"Invented.","releaseInfo":"2026",
                   "imdbRating":"6.9","genres":["Action"],"genre":["Action"],
                   "imdb_id":"tt0000101","slug":"fixture-trending","year":2026,
                   "behaviorHints":{"defaultVideoId":"tt0000101"},
                   "app_extras":{"cast":[]},"trailers":[]},
                  {"id":"tmdb:102","type":"movie","name":"Fixture Second Film",
                   "releaseInfo":"2025","imdbRating":null,"logo":null,"genres":[],"genre":["Drama"]}
                ]}"#,
            ),
        ),
        (
            "/catalog/movie/tmdb.search/search=fixture.json",
            (
                200,
                // Live TMDB search adds a top-level `query` echo.
                r#"{"query":"fixture","metas":[
                  {"id":"tmdb:101","type":"movie","name":"Fixture Trending Film",
                   "releaseInfo":"2026","genres":["Action"],"genre":["Action"],"logo":null}
                ]}"#,
            ),
        ),
        (
            "/catalog/series/tmdb.search/search=fixture.json",
            // Live series search answered 504 while movie search
            // succeeded: partial results, one attributed error.
            (504, "error code: 504"),
        ),
        (
            "/meta/movie/tmdb:101.json",
            (
                200,
                r#"{"meta":{"id":"tmdb:101","type":"movie","name":"Fixture Trending Film",
                    "releaseInfo":"2026","released":"2026-01-01T00:00:00.000Z",
                    "runtime":"2h32min","imdbRating":"6.9","genres":["Action"],
                    "genre":["Action"],"director":["Fixture Director"],"writer":[],
                    "links":[],"trailers":[],"trailerStreams":[],"ageRating":"PG-13",
                    "app_extras":{"cast":[]},"behaviorHints":{"defaultVideoId":"tt0000101",
                    "hasScheduledVideos":false}}}"#,
            ),
        ),
    ]));
    let svc = service();
    let info = svc.install_extension(&fixture.base).await.unwrap();
    assert_eq!(info.id(), "org.example.tmdb-shaped");
    assert!(info.enabled(), "configurable but not required: enabled");

    let page = svc
        .catalogs(&CatalogQuery::browse().only_catalog(CatalogKey {
            addon_id: info.id().to_owned(),
            catalog_kind: "movie".into(),
            catalog_id: "tmdb.trending".into(),
        }))
        .await
        .unwrap();
    let row = &page.rows[0];
    assert!(row.error.is_none(), "{row:?}");
    assert_eq!(row.entries.len(), 2, "null logo/rating items kept");
    assert_eq!(row.entries[0].item.genres, ["Action"]);
    assert_eq!(
        row.entries[1].item.genres,
        ["Drama"],
        "singular genre union"
    );
    assert_eq!(row.next_skip, Some(2), "skip declared: raw-count offset");

    let results = svc.search("fixture", None).await.unwrap();
    assert_eq!(results.entries.len(), 1, "movie search landed");
    assert_eq!(results.errors.len(), 1, "series 504 attributed");
    assert_eq!(results.errors[0].catalog_kind, "series");

    let detail = svc.details(&row.entries[0]).await.unwrap();
    assert_eq!(detail.external_id, "tmdb:101");
    assert_eq!(
        detail.play_target_id(),
        Some("tt0000101"),
        "defaultVideoId is the stream identity, not the meta id"
    );
    assert!(detail.details.episodes.is_empty());
}

#[tokio::test]
async fn streaming_catalogs_shaped_catalog_only_provider() {
    let fixture = Fixture::start(HashMap::from([
        (
            "/manifest.json",
            (
                200,
                r#"{"id":"org.example.streaming-shaped","version":"1.1.1",
                    "name":"Streaming Shaped Fixture","resources":["catalog"],
                    "types":["movie","series"],"idPrefixes":["tt"],
                    "behaviorHints":{"configurable":true},
                    "catalogs":[
                      {"type":"movie","id":"nfx","name":"Netflix"},
                      {"type":"series","id":"nfx","name":"Netflix"}
                    ]}"#,
            ),
        ),
        (
            "/catalog/movie/nfx.json",
            (
                200,
                // Rich previews: far more than MetaPreview keeps,
                // including nulls and singular `genre`.
                r#"{"metas":[
                  {"id":"tt0000201","type":"movie","name":"Fixture Streamed Film",
                   "poster":"https://example.invalid/p.jpg","background":"https://example.invalid/b.jpg",
                   "logo":"https://example.invalid/l.png","description":"Invented.",
                   "releaseInfo":"2026","released":null,"imdbRating":"7.7",
                   "genres":["Action","Comedy"],"genre":["Action"],
                   "cast":["Fixture Actor"],"director":["Fixture Director"],"writer":[],
                   "country":"Fixtureland","awards":null,"year":2026,"runtime":"1h40min",
                   "slug":"fixture-streamed","imdb_id":"tt0000201","moviedb_id":201,
                   "popularities":{"tmdb":1.0},"credits_cast":[],"trailers":[],
                   "behaviorHints":{"defaultVideoId":"tt0000201"}},
                  {"id":"tt0000202","type":"movie","name":"Fixture Unrated Film",
                   "releaseInfo":"2003","imdbRating":null,"genres":[],"genre":["Drama"]}
                ]}"#,
            ),
        ),
    ]));
    let svc = service();
    let info = svc.install_extension(&fixture.base).await.unwrap();
    assert!(info.enabled());

    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    // Only the movie catalog has a route; series 404s as a row
    // error without taking the movie row down.
    let movie_row = page
        .rows
        .iter()
        .find(|row| row.catalog_kind == "movie")
        .unwrap();
    assert_eq!(movie_row.entries.len(), 2);
    assert_eq!(movie_row.entries[0].item.genres, ["Action", "Comedy"]);
    assert_eq!(movie_row.entries[1].item.genres, ["Drama"]);
    assert_eq!(movie_row.next_skip, None, "no skip extra declared");

    // No search catalog declared: search queries nothing.
    let results = svc.search("fixture", None).await.unwrap();
    assert!(results.entries.is_empty() && results.errors.is_empty());
    assert_eq!(fixture.hits_containing("search="), 0);

    // Catalog-only: meta is refused locally, never fetched.
    let err = svc.details(&movie_row.entries[0]).await.unwrap_err();
    assert!(err.to_string().contains("does not serve meta"), "{err}");
    assert_eq!(fixture.hits_containing("/meta/"), 0);
}

#[tokio::test]
async fn kitsu_shaped_anime_catalog_search_and_meta() {
    let fixture = Fixture::start(HashMap::from([
        (
            "/manifest.json",
            (
                200,
                r#"{"id":"org.example.kitsu-shaped","version":"0.0.10",
                    "name":"Kitsu Shaped Fixture",
                    "resources":["catalog","meta","subtitles"],
                    "types":["anime","movie","series"],
                    "idPrefixes":["kitsu","mal","anilist","anidb"],
                    "catalogs":[
                      {"type":"anime","id":"kitsu-anime-trending","name":"Kitsu Trending"},
                      {"type":"anime","id":"kitsu-anime-airing","name":"Kitsu Top Airing",
                       "genres":["Action","Drama"],
                       "extra":[{"name":"genre","options":["Action","Drama"],"optionsLimit":2},
                                {"name":"skip"}]},
                      {"type":"anime","id":"kitsu-anime-list","name":"Kitsu",
                       "extra":[{"name":"search","isRequired":true},
                                {"name":"lastVideosIds"},{"name":"skip"}]},
                      {"type":"series","id":"kitsu-anime-last-videos","name":"Last videos",
                       "extra":[{"name":"lastVideosIds","isRequired":true}]}
                    ]}"#,
            ),
        ),
        (
            "/catalog/anime/kitsu-anime-trending.json",
            (
                200,
                // Trending previews are sparse: empty genres,
                // null logo/background/imdb_id on some items.
                r#"{"cacheMaxAge":43200,"metas":[
                  {"id":"kitsu:301","type":"series","name":"Fixture Anime Show",
                   "poster":"https://example.invalid/p.jpg","background":null,"logo":null,
                   "description":"Invented.","releaseInfo":"2013","runtime":"24 min",
                   "imdbRating":"8.4","genres":[],"kitsu_id":301,"imdb_id":null,
                   "animeType":"TV","aliases":[],"trailers":[],"links":[]},
                  {"id":"kitsu:302","type":"movie","name":"Fixture Anime Film",
                   "poster":"https://example.invalid/p2.jpg","releaseInfo":"2016",
                   "imdbRating":"7.9","genres":[],"kitsu_id":302,"imdb_id":"tt0000302"}
                ]}"#,
            ),
        ),
        (
            "/catalog/anime/kitsu-anime-list/search=fixture.json",
            (
                200,
                r#"{"cacheMaxAge":43200,"metas":[
                  {"id":"kitsu:301","type":"series","name":"Fixture Anime Show",
                   "releaseInfo":"2013-2014","imdbRating":"8.4",
                   "genres":["Action","Drama"],"kitsu_id":301}
                ]}"#,
            ),
        ),
        (
            "/meta/series/kitsu:301.json",
            (
                200,
                r#"{"cacheMaxAge":43200,"meta":{"id":"kitsu:301","type":"series",
                    "name":"Fixture Anime Show","releaseInfo":"2013","runtime":"24 min",
                    "imdbRating":"8.4","genres":["Action","Drama"],"kitsu_id":301,
                    "slug":"fixture-anime-show","status":"finished","year":2013,
                    "videos":[
                      {"id":"kitsu:301:1","title":"Episode One","season":1,"episode":1,
                       "runtime":"24 min","released":"2013-04-01T00:00:00.000Z"},
                      {"id":"kitsu:301:2","title":"Episode Two","season":1,"episode":2,
                       "runtime":"24 min","released":"2013-04-08T00:00:00.000Z"}
                    ]}}"#,
            ),
        ),
    ]));
    let svc = service();
    let info = svc.install_extension(&fixture.base).await.unwrap();
    assert!(info.enabled());

    // Browse planning: trending + airing only. The search
    // catalog and the internal lastVideosIds-required catalog
    // are never queried for browsing.
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    let planned: Vec<&str> = page
        .rows
        .iter()
        .map(|row| row.catalog_id.as_str())
        .collect();
    assert_eq!(planned, ["kitsu-anime-trending", "kitsu-anime-airing"]);
    assert_eq!(fixture.hits_containing("last-videos"), 0);
    let trending = &page.rows[0];
    assert!(trending.error.is_none(), "{trending:?}");
    assert_eq!(trending.entries.len(), 2);
    assert_eq!(trending.entries[0].addon_kind, "series");
    assert_eq!(trending.entries[1].addon_kind, "movie");
    assert!(trending.entries[0].item.genres.is_empty(), "sparse preview");

    let results = svc.search("fixture", None).await.unwrap();
    assert_eq!(results.entries.len(), 1);
    assert!(results.errors.is_empty());
    assert_eq!(results.entries[0].item.genres, ["Action", "Drama"]);

    let detail = svc.details(&trending.entries[0]).await.unwrap();
    assert_eq!(detail.external_id, "kitsu:301");
    assert_eq!(detail.details.episodes.len(), 2);
    assert_eq!(detail.details.item.genres, ["Action", "Drama"]);
    assert_eq!(detail.seasons.len(), 1);
}
