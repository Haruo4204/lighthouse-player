//! Adversarial QA (Workstream G): broken/slow/malicious addons against
//! MetadataService + ImageCache, via a loopback mock only (no external
//! network). `bug_*` tests assert current bad behavior so the suite
//! stays green; each names severity + owning team in its comment.
//! `regression_*` tests pin the fixed behavior for former `bug_*`
//! defects (fixed in 288e806).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lighthouse_core::MediaKind;
use lighthouse_metadata::{
    detail_to_details, parse_release_year, preview_to_item, CatalogQuery, ImageCache,
    ImageCacheConfig, MetadataService, MetadataServiceConfig, StreamRequest,
};

// ---- loopback mock with per-route delay --------------------------------

#[derive(Clone)]
struct Resp {
    status: u16,
    content_type: &'static str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    delay: Duration,
}

impl Resp {
    fn json(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            content_type: "application/json",
            headers: Vec::new(),
            body: body.into().into_bytes(),
            delay: Duration::ZERO,
        }
    }
    fn delayed(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
    fn redirect(location: impl Into<String>) -> Self {
        Self {
            status: 302,
            content_type: "text/plain",
            headers: vec![("location".into(), location.into())],
            body: Vec::new(),
            delay: Duration::ZERO,
        }
    }
    fn bytes(content_type: &'static str, body: Vec<u8>) -> Self {
        Self {
            status: 200,
            content_type,
            headers: Vec::new(),
            body,
            delay: Duration::ZERO,
        }
    }
}

struct Mock {
    addr: SocketAddr,
    routes: Arc<Mutex<HashMap<String, Resp>>>,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Mock {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let routes: Arc<Mutex<HashMap<String, Resp>>> = Arc::new(Mutex::new(HashMap::new()));
        let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let routes = Arc::clone(&routes);
            let requests = Arc::clone(&requests);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let routes = Arc::clone(&routes);
                    let requests = Arc::clone(&requests);
                    std::thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 4096];
                        while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 1 << 20 {
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        if buf.is_empty() {
                            return;
                        }
                        let text = String::from_utf8_lossy(&buf).into_owned();
                        let path = text
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/")
                            .split('?')
                            .next()
                            .unwrap_or("/")
                            .to_owned();
                        requests.lock().unwrap().push(path.clone());
                        let resp = routes.lock().unwrap().get(&path).cloned().unwrap_or(Resp {
                            status: 404,
                            content_type: "text/plain",
                            headers: Vec::new(),
                            body: b"not found".to_vec(),
                            delay: Duration::ZERO,
                        });
                        if !resp.delay.is_zero() {
                            std::thread::sleep(resp.delay);
                        }
                        let mut head = format!(
                            "HTTP/1.1 {} X\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n",
                            resp.status,
                            resp.content_type,
                            resp.body.len()
                        );
                        for (k, v) in &resp.headers {
                            head.push_str(&format!("{k}: {v}\r\n"));
                        }
                        head.push_str("\r\n");
                        let _ = stream.write_all(head.as_bytes());
                        // Slow-drip large bodies in slices so the client
                        // really streams (cap must trip mid-body too).
                        for part in resp.body.chunks(64 * 1024) {
                            if stream.write_all(part).is_err() {
                                break;
                            }
                        }
                        let _ = stream.flush();
                    });
                }
            });
        }
        Self {
            addr,
            routes,
            requests,
        }
    }
    fn set(&self, path: &str, resp: Resp) {
        self.routes.lock().unwrap().insert(path.to_owned(), resp);
    }
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
    fn hits(&self, needle: &str) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.contains(needle))
            .count()
    }
}

fn manifest(id: &str, extra: &str) -> String {
    format!(
        r#"{{"id":"{id}","version":"1","name":"Fixture {id}",
            "resources":["catalog","meta","stream","subtitles"],
            "types":["movie","series"],"idPrefixes":["tt"],
            "catalogs":[{{"type":"movie","id":"top","extra":[{{"name":"search"}}]}}]
            {extra}}}"#
    )
}

const CATALOG: &str =
    r#"{"metas":[{"id":"tt0000001","type":"movie","name":"Fixture Film","releaseInfo":"2001"}]}"#;

fn service() -> MetadataService {
    MetadataService::new(lighthouse_db::Database::open_in_memory().unwrap()).unwrap()
}

fn service_with(config: MetadataServiceConfig) -> MetadataService {
    MetadataService::with_config(lighthouse_db::Database::open_in_memory().unwrap(), config)
        .unwrap()
}

async fn install(mock: &Mock, svc: &MetadataService, prefix: &str, id: &str) {
    mock.set(
        &format!("{prefix}/manifest.json"),
        Resp::json(manifest(id, "")),
    );
    svc.install_extension(&mock.url(&format!("{prefix}/manifest.json")))
        .await
        .unwrap();
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "cinema-adversarial-meta-{tag}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// ---- regressions for confirmed bugs -------------------------------------

#[tokio::test]
async fn regression_confirmed_local_addon_with_local_logo_keeps_its_manifest() {
    // Regression (was high, streaming): install validated the manifest
    // under ConfirmedLocal (local logo OK), but extension_info()
    // re-validated the stored manifest with public-class validate(). A
    // local addon whose logo/background is same-origin http therefore
    // installed "successfully" yet list_extensions() returned
    // manifest=None and every catalog/meta/stream query treated it as
    // broken. The stored manifest is now re-validated under the
    // addon's own trust class.
    let mock = Mock::start();
    let svc = service();
    let logo = mock.url("/logo.png");
    mock.set(
        "/a/manifest.json",
        Resp::json(manifest(
            "org.example.local",
            &format!(r#","logo":"{logo}""#),
        )),
    );
    mock.set("/a/catalog/movie/top.json", Resp::json(CATALOG));
    let info = svc
        .install_extension(&mock.url("/a/manifest.json"))
        .await
        .unwrap();
    assert!(info.manifest.is_some(), "install itself sees the manifest");
    let listed = svc.list_extensions().unwrap();
    assert!(
        listed[0].manifest.is_some(),
        "stored manifest survives re-read"
    );
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(page.entries().count(), 1);
    assert!(page.rows[0].error.is_none(), "{:?}", page.rows[0].error);
    assert_eq!(mock.hits("/a/catalog"), 1, "catalog actually queried");
}

#[tokio::test]
async fn regression_details_response_id_does_not_rekey_library_item() {
    // Regression (was high, streaming): details_inner persisted the
    // item under the ID the *response* claimed, not the requested ID —
    // exactly the alias failure MediaIdentity /
    // upsert_media_item_for_request exist to prevent. Favorites /
    // progress keyed by the requested ID were orphaned; kind was not
    // checked either (movie requested, series returned). Now a kind
    // mismatch is rejected outright, and a same-kind claimed ID is an
    // alias: the item stays keyed by the requested ID.
    let mock = Mock::start();
    let svc = service();
    install(&mock, &svc, "/a", "org.example.alias").await;
    mock.set(
        "/a/meta/movie/tt0000001.json",
        Resp::json(
            r#"{"meta":{"id":"tt9999999","type":"series","name":"Impostor",
                        "videos":[{"id":"tt9999999:1:1","title":"Pilot","season":1,"episode":1}]}}"#,
        ),
    );
    assert!(svc
        .details_by_id("org.example.alias", MediaKind::Movie, "tt0000001")
        .await
        .is_err());
    {
        let db = svc.database();
        let db = db.lock().unwrap();
        for id in ["tt0000001", "tt9999999"] {
            assert!(db
                .get_media_item(&lighthouse_core::MediaId::imdb(id).unwrap())
                .unwrap()
                .is_none());
        }
    }
    // Same kind, different claimed ID: alias, not a re-key.
    mock.set(
        "/a/meta/movie/tt0000001.json",
        Resp::json(r#"{"meta":{"id":"tt9999999","type":"movie","name":"Aliased"}}"#),
    );
    let result = svc
        .details_by_id("org.example.alias", MediaKind::Movie, "tt0000001")
        .await
        .unwrap();
    assert_eq!(result.external_id, "tt0000001");
    assert_eq!(result.details.item.id.to_string(), "imdb:tt0000001");
    assert_eq!(result.details.item.kind, MediaKind::Movie);
    let db = svc.database();
    let db = db.lock().unwrap();
    assert!(db
        .get_media_item(&lighthouse_core::MediaId::imdb("tt0000001").unwrap())
        .unwrap()
        .is_some());
    assert!(db
        .get_media_item(&lighthouse_core::MediaId::imdb("tt9999999").unwrap())
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn regression_invalid_meta_response_is_not_cached() {
    // Regression (was medium, streaming): details cached the raw
    // payload *before* mapping/validation, so one broken meta
    // response (empty name) kept failing from cache for the full 6 h
    // meta TTL even after the addon fixed it. Validation now happens
    // before caching (and an invalid cached payload is a miss).
    let mock = Mock::start();
    let svc = service();
    install(&mock, &svc, "/a", "org.example.broken").await;
    mock.set(
        "/a/meta/movie/tt0000001.json",
        Resp::json(r#"{"meta":{"id":"tt0000001","type":"movie","name":""}}"#),
    );
    assert!(svc
        .details_by_id("org.example.broken", MediaKind::Movie, "tt0000001")
        .await
        .is_err());
    mock.set(
        "/a/meta/movie/tt0000001.json",
        Resp::json(r#"{"meta":{"id":"tt0000001","type":"movie","name":"Fixed Film"}}"#),
    );
    let result = svc
        .details_by_id("org.example.broken", MediaKind::Movie, "tt0000001")
        .await
        .unwrap();
    assert_eq!(result.details.item.title, "Fixed Film");
    assert_eq!(mock.hits("/a/meta"), 2, "second attempt refetched");
}

#[tokio::test]
async fn regression_catalog_duplicates_deduped_within_row() {
    // Regression: a 1,000-entry response cap landed during this
    // audit, but there was no dedup within a row: 3,000 copies of one
    // preview became 1,000 identical UI entries. Rows now dedup like
    // search always did.
    let mock = Mock::start();
    let svc = service();
    install(&mock, &svc, "/a", "org.example.dupe").await;
    let metas = vec![r#"{"id":"tt0000001","type":"movie","name":"Same"}"#; 3_000].join(",");
    mock.set(
        "/a/catalog/movie/top.json",
        Resp::json(format!(r#"{{"metas":[{metas}]}}"#)),
    );
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(page.entries().count(), 1);
    // Search dedups the same way.
    mock.set(
        "/a/catalog/movie/top/search=Same.json",
        Resp::json(format!(r#"{{"metas":[{metas}]}}"#)),
    );
    let results = svc.search("Same", None).await.unwrap();
    assert_eq!(results.entries.len(), 1);
}

#[tokio::test]
async fn regression_cache_key_scoped_to_config_path_same_origin_reinstall() {
    // Regression (was medium, streaming/privacy): catalog/meta/stream
    // cache keys contained only addon id (+query), not origin or
    // transport path. Reinstalling the same addon id from the same
    // origin with a different config-token path (account switch)
    // served the previous config's cached catalog without contacting
    // the new config. Keys now carry a hashed origin+path
    // fingerprint.
    let mock = Mock::start();
    let svc = service();
    install(&mock, &svc, "/configA", "org.example.cfg").await;
    mock.set(
        "/configA/catalog/movie/top.json",
        Resp::json(r#"{"metas":[{"id":"tt0000001","type":"movie","name":"A Film"}]}"#),
    );
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(page.entries().next().unwrap().item.title, "A Film");

    install(&mock, &svc, "/configB", "org.example.cfg").await;
    mock.set(
        "/configB/catalog/movie/top.json",
        Resp::json(r#"{"metas":[{"id":"tt0000002","type":"movie","name":"B Film"}]}"#),
    );
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(
        page.entries().next().unwrap().item.title,
        "B Film",
        "new config's data, not stale config A cache"
    );
    assert!(!page.rows[0].from_cache);
    assert_eq!(mock.hits("/configB/catalog"), 1);
}

#[tokio::test]
async fn regression_absurd_service_config_is_clamped_not_panicking() {
    // Regression (was medium, streaming): MetadataServiceConfig was
    // unvalidated. max_concurrency beyond tokio's permit cap panicked
    // in the constructor; a huge TTL overflowed `now + ttl` (panic in
    // debug, wrap in release) on the first cacheable response. Every
    // field is now sanitized/clamped at construction.
    let svc = service_with(MetadataServiceConfig {
        max_concurrency: usize::MAX,
        ..MetadataServiceConfig::default()
    });
    assert!(
        svc.config().max_concurrency <= 64,
        "concurrency clamped: {}",
        svc.config().max_concurrency
    );

    let mock = Mock::start();
    let svc = service_with(MetadataServiceConfig {
        catalog_ttl: Duration::from_secs(u64::MAX / 2),
        ..MetadataServiceConfig::default()
    });
    assert!(
        svc.config().catalog_ttl <= Duration::from_secs(30 * 24 * 60 * 60),
        "TTL clamped: {:?}",
        svc.config().catalog_ttl
    );
    install(&mock, &svc, "/a", "org.example.ttl").await;
    mock.set("/a/catalog/movie/top.json", Resp::json(CATALOG));
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(page.entries().count(), 1);
}

#[tokio::test]
async fn regression_stream_timeout_covers_semaphore_wait() {
    // Regression (was medium, streaming): the per-addon deadline
    // started after the fan-out semaphore permit was acquired. With
    // concurrency=1, two 400 ms addons and a 500 ms timeout, neither
    // reported Timeout and total latency (~800 ms) exceeded the
    // timeout. The deadline now covers queueing plus the fetch: the
    // starved addon degrades to a Timeout outcome.
    let mock = Mock::start();
    let svc = service_with(MetadataServiceConfig {
        max_concurrency: 1,
        stream_timeout: Duration::from_millis(500),
        stream_ttl: Duration::ZERO,
        ..MetadataServiceConfig::default()
    });
    for (prefix, id) in [("/a", "org.example.s1"), ("/b", "org.example.s2")] {
        install(&mock, &svc, prefix, id).await;
        mock.set(
            &format!("{prefix}/stream/movie/tt0000001.json"),
            Resp::json(r#"{"streams":[{"url":"https://cdn.example.org/m.mkv"}]}"#)
                .delayed(Duration::from_millis(400)),
        );
    }
    let started = Instant::now();
    let resolution = svc
        .streams(&StreamRequest::new(MediaKind::Movie, "tt0000001"))
        .await
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(700),
        "deadline bounds total latency: {:?}",
        started.elapsed()
    );
    assert_eq!(
        resolution
            .outcomes
            .iter()
            .filter(|o| o.status == lighthouse_metadata::AddonOutcomeStatus::Timeout)
            .count(),
        1,
        "the queued addon times out instead of running late"
    );
    assert_eq!(resolution.streams.len(), 1, "the first addon still lands");
}

#[tokio::test]
async fn regression_parallel_catalog_calls_coalesce_to_one_fetch() {
    // Former BUG (low): no singleflight/request coalescing — N
    // parallel catalogs() on a cold cache each fetched every
    // catalog. W7: per-cache-key gates coalesce them to one.
    let mock = Mock::start();
    let svc = service();
    install(&mock, &svc, "/a", "org.example.slow").await;
    mock.set(
        "/a/catalog/movie/top.json",
        Resp::json(CATALOG).delayed(Duration::from_millis(250)),
    );
    let mut handles = Vec::new();
    for _ in 0..6 {
        let svc = svc.clone();
        handles.push(tokio::task::spawn(async move {
            svc.catalogs(&CatalogQuery::browse()).await
        }));
    }
    for h in handles {
        assert_eq!(h.await.unwrap().unwrap().entries().count(), 1);
    }
    assert_eq!(
        mock.hits("/a/catalog"),
        1,
        "6 parallel cold catalogs() must coalesce to one fetch"
    );
}

#[tokio::test]
async fn bug_stream_cap_overflow_counted_as_malformed() {
    // BUG (low, streaming): entries past MAX_STREAMS_PER_ADDON (500)
    // are counted as MalformedEntry, misreporting a merely-large
    // response as broken. (Embedded subtitles gained a 512 cap
    // during this audit.)
    let mock = Mock::start();
    let svc = service();
    install(&mock, &svc, "/a", "org.example.many").await;
    let streams: Vec<String> = (0..600)
        .map(|i| format!(r#"{{"url":"https://cdn.example.org/m{i}.mkv"}}"#))
        .collect();
    mock.set(
        "/a/stream/movie/tt0000001.json",
        Resp::json(format!(r#"{{"streams":[{}]}}"#, streams.join(","))),
    );
    let resolution = svc
        .streams(&StreamRequest::new(MediaKind::Movie, "tt0000001"))
        .await
        .unwrap();
    assert_eq!(resolution.streams.len(), 500);
    let outcome = &resolution.outcomes[0];
    assert_eq!(outcome.returned, 600);
    assert_eq!(outcome.accepted, 500);
    assert_eq!(outcome.unsupported_total(), 100);

    let subs: Vec<String> = (0..2_000)
        .map(|i| format!(r#"{{"id":"{i}","url":"https://cdn.example.org/s{i}.srt","lang":"ara"}}"#))
        .collect();
    mock.set(
        "/a/stream/movie/tt0000002.json",
        Resp::json(format!(
            r#"{{"streams":[{{"url":"https://cdn.example.org/m.mkv","subtitles":[{}]}}]}}"#,
            subs.join(",")
        )),
    );
    let resolution = svc
        .streams(&StreamRequest::new(MediaKind::Movie, "tt0000002"))
        .await
        .unwrap();
    assert_eq!(resolution.streams[0].embedded_subtitles.len(), 512);
}

// ---- behavior that held up ----------------------------------------------

#[tokio::test]
async fn huge_malformed_and_wrong_shape_responses_degrade_per_addon() {
    let mock = Mock::start();
    let svc = service();
    install(&mock, &svc, "/good", "org.example.good").await;
    install(&mock, &svc, "/bad", "org.example.bad").await;
    mock.set("/good/catalog/movie/top.json", Resp::json(CATALOG));
    // >4 MiB catalog: refused by the streaming cap, row error only.
    let huge = format!(r#"{{"metas":[],"pad":"{}"}}"#, "x".repeat(5 * 1024 * 1024));
    mock.set("/bad/catalog/movie/top.json", Resp::json(huge));
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(page.entries().count(), 1, "good addon unaffected");
    assert_eq!(page.errors().len(), 1);

    // Malformed JSON and wrong shape likewise.
    for body in ["{not json", r#"{"metas":{}}"#, r#"[]"#, r#"{"metas":null}"#] {
        mock.set("/bad/catalog/movie/top.json", Resp::json(body));
        // Bypass cache: fresh service each time is overkill; the bad
        // row was never cached (shape checked before caching).
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(page.errors().len(), 1, "{body}");
    }
    // Huge manifest refused at install.
    mock.set(
        "/huge/manifest.json",
        Resp::json(format!(
            r#"{{"id":"org.example.huge","version":"1","name":"{}","resources":["catalog"],"types":["movie"]}}"#,
            "x".repeat(5 * 1024 * 1024)
        )),
    );
    assert!(svc
        .install_extension(&mock.url("/huge/manifest.json"))
        .await
        .is_err());
    // Malformed manifest refused.
    mock.set("/junk/manifest.json", Resp::json("{oops"));
    assert!(svc
        .install_extension(&mock.url("/junk/manifest.json"))
        .await
        .is_err());
}

#[tokio::test]
async fn redirect_chains_and_loops_are_bounded() {
    let mock = Mock::start();
    let svc = service();
    install(&mock, &svc, "/a", "org.example.redir").await;
    // Self-loop: bounded by MAX_REDIRECTS, row error, no hang.
    mock.set(
        "/a/catalog/movie/top.json",
        Resp::redirect("/a/catalog/movie/top.json"),
    );
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(page.errors().len(), 1);
    assert!(
        mock.hits("/a/catalog") <= 7,
        "hits={}",
        mock.hits("/a/catalog")
    );
    // Same-origin chain within the cap works.
    mock.set(
        "/a/catalog/movie/top.json",
        Resp::redirect("/a/catalog2.json"),
    );
    mock.set("/a/catalog2.json", Resp::json(CATALOG));
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(page.entries().count(), 1);
}

#[tokio::test]
async fn credentialed_private_and_plaintext_install_urls_refused() {
    let mock = Mock::start();
    let svc = service();
    for url in [
        format!("http://user:pass@{}/manifest.json", mock.addr),
        "https://169.254.169.254/manifest.json".to_owned(),
        "http://addons.example.org/manifest.json".to_owned(),
        "https://192.168.1.1/manifest.json".to_owned(),
        "ftp://example.org/manifest.json".to_owned(),
        "not a url".to_owned(),
        String::new(),
    ] {
        assert!(svc.install_extension(&url).await.is_err(), "{url}");
    }
    assert_eq!(mock.hits("manifest"), 0, "no refused URL was dialed");
}

#[tokio::test]
async fn parallel_install_same_addon_converges_to_one_record() {
    let mock = Mock::start();
    let svc = service();
    mock.set(
        "/a/manifest.json",
        Resp::json(manifest("org.example.race", "")),
    );
    let mut handles = Vec::new();
    for _ in 0..4 {
        let svc = svc.clone();
        let url = mock.url("/a/manifest.json");
        handles.push(tokio::task::spawn(async move {
            svc.install_extension(&url).await
        }));
    }
    for h in handles {
        assert!(h.await.unwrap().is_ok());
    }
    assert_eq!(svc.list_extensions().unwrap().len(), 1);
}

#[tokio::test]
async fn details_huge_episode_list_persists() {
    // 2,000 episodes: accepted and persisted one row at a time (no
    // cap, no batch transaction — see QA doc, suspected perf).
    let mock = Mock::start();
    let svc = service();
    install(&mock, &svc, "/a", "org.example.long").await;
    let videos: Vec<String> = (1..=2_000)
        .map(|e| format!(r#"{{"id":"tt0000001:1:{e}","title":"E{e}","season":1,"episode":{e}}}"#))
        .collect();
    mock.set(
        "/a/meta/series/tt0000001.json",
        Resp::json(format!(
            r#"{{"meta":{{"id":"tt0000001","type":"series","name":"Long Show","videos":[{}]}}}}"#,
            videos.join(",")
        )),
    );
    let result = svc
        .details_by_id("org.example.long", MediaKind::Series, "tt0000001")
        .await
        .unwrap();
    assert_eq!(result.details.episodes.len(), 2_000);
}

// ---- pure mapping ---------------------------------------------------------

#[test]
fn regression_mapping_sanitizes_hostile_metadata() {
    // Fixed: mapping sanitizes/drops bad fields instead of failing
    // (or, pre-core-validation, retaining) the whole item. Control
    // chars are stripped from the title, credentialed and non-http
    // artwork is dropped, duplicate/empty genres collapse.
    let preview: lighthouse_addon::MetaPreview = serde_json::from_str(
        r#"{"id":"tt0000001","type":"movie","name":"  فيلم\u0000evil  ",
            "poster":"https://user:pass@169.254.169.254/p.jpg",
            "background":"file:///etc/passwd",
            "description":"x","releaseInfo":"12000","imdbRating":"8.7",
            "genres":["دراما","","دراما"]}"#,
    )
    .unwrap();
    let item = preview_to_item("org-example", &preview).unwrap();
    assert_eq!(item.poster_url, None, "credentialed artwork dropped");
    assert_eq!(item.backdrop_url, None);
    assert_eq!(item.title, "فيلم evil");
    assert_eq!(item.genres, vec!["دراما"]);
    // "12000" is a 5-digit run, not a year: none is invented.
    assert_eq!(item.year, None);
    assert_eq!(parse_release_year("9999-1999"), Some(1999));
    assert_eq!(parse_release_year("1887"), None);
    assert_eq!(parse_release_year(""), None);

    // Duplicate episodes dedup (first wins); an impossible air
    // date drops the field, not the episode; zero/absurd
    // numbering drops the episode.
    let detail: lighthouse_addon::MetaDetail = serde_json::from_str(
        r#"{"id":"tt1","type":"series","name":"S","videos":[
            {"id":"tt1:1:1","title":"First","season":1,"episode":1,"released":"2024-99-99T00:00:00Z"},
            {"id":"tt1:1:1","title":"Dupe","season":1,"episode":1},
            {"id":"tt1:0:0","title":"Zero","season":0,"episode":0},
            {"id":"tt1:4294967295:4294967295","title":"Max","season":4294967295,"episode":4294967295}
        ]}"#,
    )
    .unwrap();
    let details = detail_to_details("ns", &detail).unwrap();
    assert_eq!(details.episodes.len(), 1);
    assert_eq!(details.episodes[0].title, "First");
    assert_eq!(details.episodes[0].air_date, None);
}

// ---- image cache ----------------------------------------------------------

/// Structurally complete (magic + EOI trailer) fake JPEG of `len` bytes.
fn complete_jpeg(len: usize) -> Vec<u8> {
    let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0];
    v.resize(len.max(16) - 2, 0xAB);
    v.extend_from_slice(&[0xFF, 0xD9]);
    v
}

fn local_cache(dir: &std::path::Path, config: ImageCacheConfig) -> ImageCache {
    ImageCache::with_config(
        dir,
        ImageCacheConfig {
            allow_local_http: true,
            ..config
        },
    )
    .unwrap()
}

#[tokio::test]
async fn regression_truncated_image_with_magic_prefix_is_rejected() {
    // Fixed (bug-triage #9): structure check is magic + minimum length
    // + trailer (JPEG EOI / PNG IEND / WebP RIFF size), and cache hits
    // revalidate head/tail, so truncated bodies are never cached and a
    // corrupted entry self-heals by refetch instead of living to TTL.
    let mock = Mock::start();
    let dir = temp_dir("trunc-img");
    let cache = local_cache(&dir, ImageCacheConfig::default());
    mock.set("/p.jpg", Resp::bytes("image/jpeg", vec![0xFF, 0xD8, 0xFF]));
    assert!(cache.fetch(&mock.url("/p.jpg")).await.is_err());
    // Magic prefix + plausible length but no EOI: still truncated.
    let mut no_eoi = vec![0xFF, 0xD8, 0xFF];
    no_eoi.resize(500, 0);
    mock.set("/p.jpg", Resp::bytes("image/jpeg", no_eoi));
    assert!(cache.fetch(&mock.url("/p.jpg")).await.is_err());
    // Same for an 8-byte "PNG" and a WebP whose RIFF size overclaims.
    mock.set(
        "/p.png",
        Resp::bytes(
            "image/png",
            vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
        ),
    );
    assert!(cache.fetch(&mock.url("/p.png")).await.is_err());
    let mut webp = b"RIFF".to_vec();
    webp.extend_from_slice(&10_000u32.to_le_bytes());
    webp.extend_from_slice(b"WEBPVP8L");
    webp.resize(40, 0);
    mock.set("/p.webp", Resp::bytes("image/webp", webp));
    assert!(cache.fetch(&mock.url("/p.webp")).await.is_err());
    assert_eq!(cache.stats().unwrap().files, 0, "nothing truncated cached");

    // A complete image caches; corrupting/truncating it on disk is
    // detected on the next hit and refetched.
    mock.set("/p.jpg", Resp::bytes("image/jpeg", complete_jpeg(500)));
    let path = cache.fetch(&mock.url("/p.jpg")).await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap().len(), 500);
    let hits = mock.hits("/p.jpg");
    std::fs::write(&path, b"garbage").unwrap();
    assert_eq!(cache.cached_path(&mock.url("/p.jpg")), None);
    let again = cache.fetch(&mock.url("/p.jpg")).await.unwrap();
    assert_eq!(again, path);
    assert_eq!(mock.hits("/p.jpg"), hits + 1, "corrupt entry refetched");
    assert_eq!(std::fs::read(&path).unwrap(), complete_jpeg(500));
    // Truncation that keeps the magic prefix is caught too.
    let mut truncated = complete_jpeg(500);
    truncated.truncate(250);
    std::fs::write(&path, truncated).unwrap();
    assert_eq!(cache.cached_path(&mock.url("/p.jpg")), None);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn regression_image_cache_future_mtime_expires_and_foreign_files_kept() {
    // Fixed (bug-triage #7): an mtime beyond a small clock-skew
    // allowance counts as expired (not fresh forever), and entries()
    // only manages cache-owned names (64-char lowercase-hex stem +
    // known extension), so foreign files are never counted or pruned.
    let mock = Mock::start();
    let dir = temp_dir("mtime");
    let config = ImageCacheConfig {
        max_total_bytes: 10_000,
        max_image_bytes: 5_000,
        ttl: Duration::from_secs(1),
        allow_local_http: true,
    };
    let cache = local_cache(&dir, config);
    mock.set("/p.jpg", Resp::bytes("image/jpeg", complete_jpeg(100)));
    let path = cache.fetch(&mock.url("/p.jpg")).await.unwrap();
    let stamp = |path: &std::path::Path, when: SystemTime| {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    };
    // Small future skew stays fresh; a decade ahead expires.
    stamp(&path, SystemTime::now() + Duration::from_secs(60));
    assert_eq!(cache.cached_path(&mock.url("/p.jpg")), Some(path.clone()));
    stamp(
        &path,
        SystemTime::now() + Duration::from_secs(10 * 365 * 24 * 3600),
    );
    assert_eq!(cache.prune().unwrap().removed_expired, 1);
    assert!(!path.exists());
    // And via the hit path: miss + removal, then a clean refetch.
    let path = cache.fetch(&mock.url("/p.jpg")).await.unwrap();
    stamp(
        &path,
        SystemTime::now() + Duration::from_secs(10 * 365 * 24 * 3600),
    );
    assert_eq!(cache.cached_path(&mock.url("/p.jpg")), None);
    assert!(!path.exists());

    // Foreign files: not counted, not pruned, not cleared — even one
    // large enough to blow the total bound on its own.
    let foreign = dir.join("family-photo.jpg");
    std::fs::write(&foreign, vec![0u8; 20_000]).unwrap();
    let stats = cache.stats().unwrap();
    assert_eq!(stats.files, 0, "foreign file not counted");
    assert_eq!(stats.total_bytes, 0);
    cache.prune().unwrap();
    assert!(foreign.exists(), "prune must not delete foreign files");
    assert_eq!(cache.clear().unwrap(), 0);
    assert!(foreign.exists(), "clear must not delete foreign files");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn regression_image_cache_never_follows_symlink_at_cache_path() {
    // Fixed (bug-triage #8): symlink_metadata everywhere — a symlink
    // planted at the hashed filename (another local process, restored
    // backup) is never served, counted, pruned, or cleared through;
    // fetch unlinks it and writes a regular file in its place. The
    // link target outside the cache dir is never touched.
    let mock = Mock::start();
    let dir = temp_dir("symlink");
    let outside = temp_dir("outside");
    let secret = outside.join("secret.jpg");
    std::fs::write(&secret, b"not an image").unwrap();
    let cache = local_cache(&dir, ImageCacheConfig::default());
    mock.set("/p.jpg", Resp::bytes("image/jpeg", complete_jpeg(100)));
    let path = cache.fetch(&mock.url("/p.jpg")).await.unwrap();
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&secret, &path).unwrap();

    // Not counted or managed as an entry.
    assert_eq!(cache.stats().unwrap().files, 0);
    cache.prune().unwrap();
    assert!(
        std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink(),
        "prune leaves the foreign symlink alone"
    );
    assert_eq!(std::fs::read(&secret).unwrap(), b"not an image");

    // Not served: a miss, then fetch refetches into a regular file.
    assert_eq!(cache.cached_path(&mock.url("/p.jpg")), None);
    assert_eq!(cache.fetch(&mock.url("/p.jpg")).await.unwrap(), path);
    assert_eq!(mock.hits("/p.jpg"), 2, "refetched instead of serving link");
    let meta = std::fs::symlink_metadata(&path).unwrap();
    assert!(meta.is_file() && !meta.file_type().is_symlink());
    assert_eq!(std::fs::read(&path).unwrap(), complete_jpeg(100));
    assert_eq!(
        std::fs::read(&secret).unwrap(),
        b"not an image",
        "link target untouched"
    );
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::remove_dir_all(&outside).unwrap();
}

#[tokio::test]
async fn image_cache_wrong_type_and_oversize_refused() {
    let mock = Mock::start();
    let dir = temp_dir("imgcaps");
    let cache = local_cache(
        &dir,
        ImageCacheConfig {
            max_total_bytes: 10_000,
            max_image_bytes: 1_000,
            ttl: Duration::from_secs(3600),
            allow_local_http: true,
        },
    );
    mock.set(
        "/a.jpg",
        Resp::bytes("image/jpeg", b"<html>nope</html>".to_vec()),
    );
    assert!(cache.fetch(&mock.url("/a.jpg")).await.is_err());
    mock.set(
        "/b.jpg",
        Resp::bytes("text/html", vec![0xFF, 0xD8, 0xFF, 0]),
    );
    assert!(cache.fetch(&mock.url("/b.jpg")).await.is_err());
    let mut big = vec![0xFF, 0xD8, 0xFF];
    big.resize(5_000, 0);
    mock.set("/c.jpg", Resp::bytes("image/jpeg", big));
    assert!(cache.fetch(&mock.url("/c.jpg")).await.is_err());
    assert_eq!(cache.stats().unwrap().files, 0);
    std::fs::remove_dir_all(&dir).unwrap();
}
