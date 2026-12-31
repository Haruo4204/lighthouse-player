//! Division D Team 22 — simulated-addon chaos acceptance harness.
//!
//! SIMULATED ≠ REAL COMPATIBILITY. Every "addon" here is an invented
//! payload (`org.example.chaos-*`) served by a hand-rolled HTTP/1.1
//! mock on loopback (127.0.0.1, ephemeral port). No real addon, no
//! external network, no provider data. Passing this suite proves the
//! client degrades safely against these *simulated* faults; it says
//! nothing about compatibility with any real-world addon.
//!
//! Reproducibility: payloads and fault sequences are fixed literals /
//! generated from fixed ranges; the only nondeterminism is the
//! ephemeral port and wall-clock delays, which use wide margins
//! (fault delay ≫ deadline ≫ scheduler jitter). Cache TTLs are zero
//! except where stale-serving is the behavior under test, so a
//! failure can never be masked by (or pinned in) a cache.
//!
//! Scenario map (task → test):
//! - slow ................. `chaos_matrix_...` (slow-but-in-budget),
//!   `slow_addon_times_out_...`
//! - unavailable .......... `chaos_matrix_...` (503),
//!   `unavailable_and_truncated_...`
//! - malformed JSON ....... `malformed_json_matrix_...`
//! - oversized ............ `oversized_matrix_...`
//! - duplicate streams /
//!   catalog rows ......... `duplicate_streams_and_catalog_rows_...`
//! - invalid URLs ......... `invalid_urls_...`
//! - redirect abuse ....... `redirect_abuse_matrix_...`
//! - timeout partial ...... `slow_addon_times_out_...` (catalog +
//!   `streams_partial` soft deadline)
//! - transient retry ...... `transient_retry_...` (one bounded
//!   retry on 502/503/504 + transport faults; never 429/500/
//!   malformed), catalog paint-early `catalog_partial_...`
//! - fallback after
//!   failure .............. `stale_fallback_...`, plus recovery legs
//!   in the malformed / unavailable /
//!   install tests (error is not sticky)

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lighthouse_core::MediaKind;
use lighthouse_metadata::{
    AddonOutcomeStatus, CacheFreshness, CatalogPage, CatalogQuery, ImageCache, MetadataService,
    MetadataServiceConfig, SearchOutcome, StreamRequest, SubtitleRequest, UnsupportedStreamReason,
};

// ---------------------------------------------------------------------
// Simulated addon server (loopback only; see module docs)
// ---------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    /// No content-length; body streamed as HTTP chunks (the size cap
    /// must trip mid-body, not from a header).
    Chunked,
    /// Accept, read the request, close without any response.
    Drop,
    /// Declare a longer body than is sent, then close (truncation).
    Truncate,
    /// Declare `n` bytes but send the (small) body and close. With
    /// `n` over the cap the client must refuse from the header alone.
    DeclaredLength(usize),
}

#[derive(Clone)]
struct Resp {
    status: u16,
    content_type: &'static str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    /// Sleep before sending anything (slow addon).
    delay: Duration,
    /// Send headers + first half of the body, sleep, send the rest
    /// (slow-drip body).
    drip: Duration,
    mode: Mode,
}

impl Resp {
    fn json(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            content_type: "application/json",
            headers: Vec::new(),
            body: body.into().into_bytes(),
            delay: Duration::ZERO,
            drip: Duration::ZERO,
            mode: Mode::Normal,
        }
    }
    fn bytes(content_type: &'static str, body: Vec<u8>) -> Self {
        Self {
            content_type,
            body,
            ..Self::json("")
        }
    }
    fn status(status: u16) -> Self {
        Self {
            status,
            content_type: "text/plain",
            body: b"simulated addon error".to_vec(),
            ..Self::json("")
        }
    }
    fn redirect(location: impl Into<String>) -> Self {
        Self {
            status: 302,
            content_type: "text/plain",
            headers: vec![("location".into(), location.into())],
            body: Vec::new(),
            ..Self::json("")
        }
    }
    fn delayed(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
    fn drip(mut self, drip: Duration) -> Self {
        self.drip = drip;
        self
    }
    fn mode(mut self, mode: Mode) -> Self {
        self.mode = mode;
        self
    }
}

struct Sim {
    addr: SocketAddr,
    /// Per-path response queue: each hit consumes the front response;
    /// the last one repeats. This is how flapping / recovery is
    /// scripted deterministically.
    routes: Arc<Mutex<HashMap<String, VecDeque<Resp>>>>,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Sim {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let routes: Arc<Mutex<HashMap<String, VecDeque<Resp>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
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
                        let text = String::from_utf8_lossy(&buf);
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
                        let resp = {
                            let mut routes = routes.lock().unwrap();
                            match routes.get_mut(&path) {
                                Some(queue) if queue.len() > 1 => queue.pop_front().unwrap(),
                                Some(queue) => queue.front().cloned().unwrap(),
                                None => Resp::status(404),
                            }
                        };
                        if resp.mode == Mode::Drop {
                            let _ = stream.shutdown(std::net::Shutdown::Both);
                            return;
                        }
                        if !resp.delay.is_zero() {
                            std::thread::sleep(resp.delay);
                        }
                        let mut head = format!(
                            "HTTP/1.1 {} X\r\ncontent-type: {}\r\nconnection: close\r\n",
                            resp.status, resp.content_type
                        );
                        match resp.mode {
                            Mode::Chunked => head.push_str("transfer-encoding: chunked\r\n"),
                            Mode::Truncate => head.push_str(&format!(
                                "content-length: {}\r\n",
                                resp.body.len() + 100_000
                            )),
                            Mode::DeclaredLength(n) => {
                                head.push_str(&format!("content-length: {n}\r\n"))
                            }
                            _ => head.push_str(&format!("content-length: {}\r\n", resp.body.len())),
                        }
                        for (k, v) in &resp.headers {
                            head.push_str(&format!("{k}: {v}\r\n"));
                        }
                        head.push_str("\r\n");
                        if stream.write_all(head.as_bytes()).is_err() {
                            return;
                        }
                        let write_body = |stream: &mut std::net::TcpStream, body: &[u8]| {
                            if resp.mode == Mode::Chunked {
                                for part in body.chunks(64 * 1024) {
                                    if write!(stream, "{:x}\r\n", part.len()).is_err()
                                        || stream.write_all(part).is_err()
                                        || stream.write_all(b"\r\n").is_err()
                                    {
                                        return;
                                    }
                                }
                            } else {
                                for part in body.chunks(64 * 1024) {
                                    if stream.write_all(part).is_err() {
                                        return;
                                    }
                                }
                            }
                        };
                        if resp.drip.is_zero() {
                            write_body(&mut stream, &resp.body);
                        } else {
                            let half = resp.body.len() / 2;
                            write_body(&mut stream, &resp.body[..half]);
                            let _ = stream.flush();
                            std::thread::sleep(resp.drip);
                            write_body(&mut stream, &resp.body[half..]);
                        }
                        if resp.mode == Mode::Chunked {
                            let _ = stream.write_all(b"0\r\n\r\n");
                        }
                        let _ = stream.flush();
                        let _ = stream.shutdown(std::net::Shutdown::Both);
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
        self.routes
            .lock()
            .unwrap()
            .insert(path.to_owned(), VecDeque::from([resp]));
    }
    /// Scripted fault sequence: responses are served in order, the
    /// last repeats (flap → recover, fail → succeed, …).
    fn set_sequence(&self, path: &str, resps: Vec<Resp>) {
        self.routes
            .lock()
            .unwrap()
            .insert(path.to_owned(), resps.into());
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
    fn total_hits(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

// ---------------------------------------------------------------------
// Fixtures / helpers
// ---------------------------------------------------------------------

fn manifest(id: &str) -> String {
    format!(
        r#"{{"id":"{id}","version":"1","name":"Simulated {id}",
            "resources":["catalog","meta","stream","subtitles"],
            "types":["movie","series"],"idPrefixes":["tt"],
            "catalogs":[{{"type":"movie","id":"top","extra":[{{"name":"search"}}]}}]}}"#
    )
}

fn catalog(metas: &str) -> String {
    format!(r#"{{"metas":[{metas}]}}"#)
}

fn meta(id: &str, name: &str) -> String {
    format!(r#"{{"id":"{id}","type":"movie","name":"{name}","releaseInfo":"2001"}}"#)
}

/// Service with every cache TTL at zero (nothing cached, failures
/// never pinned) unless a test overrides the config.
fn service() -> MetadataService {
    service_with(MetadataServiceConfig {
        catalog_ttl: Duration::ZERO,
        meta_ttl: Duration::ZERO,
        stream_ttl: Duration::ZERO,
        subtitle_ttl: Duration::ZERO,
        ..MetadataServiceConfig::default()
    })
}

fn service_with(config: MetadataServiceConfig) -> MetadataService {
    MetadataService::with_config(lighthouse_db::Database::open_in_memory().unwrap(), config)
        .unwrap()
}

async fn install(sim: &Sim, svc: &MetadataService, prefix: &str, id: &str) {
    sim.set(&format!("{prefix}/manifest.json"), Resp::json(manifest(id)));
    svc.install_extension(&sim.url(&format!("{prefix}/manifest.json")))
        .await
        .unwrap_or_else(|e| panic!("simulated addon {id} must install: {e}"));
}

fn row<'a>(page: &'a CatalogPage, addon_id: &str) -> &'a lighthouse_metadata::CatalogRow {
    page.rows
        .iter()
        .find(|r| r.addon_id == addon_id)
        .unwrap_or_else(|| panic!("no catalog row for {addon_id}: {:?}", page.rows.len()))
}

fn titles(page: &CatalogPage) -> Vec<&str> {
    page.entries().map(|e| e.item.title.as_str()).collect()
}

// ---------------------------------------------------------------------
// Combined matrix: many faults at once, healthy addons unaffected
// ---------------------------------------------------------------------

#[tokio::test]
async fn chaos_matrix_catalog_partial_results_healthy_addons_unaffected() {
    let sim = Sim::start();
    let svc = service();
    // (prefix, id, catalog response)
    let cases: Vec<(&str, &str, Resp)> = vec![
        (
            "/good",
            "org.example.chaos-good",
            Resp::json(catalog(&meta("tt0000001", "Good Film"))),
        ),
        (
            // Slow but inside the catalog deadline: must still land.
            "/slow",
            "org.example.chaos-slow",
            Resp::json(catalog(&meta("tt0000002", "Slow Film")))
                .delayed(Duration::from_millis(300)),
        ),
        ("/down", "org.example.chaos-down", Resp::status(503)),
        (
            "/junk",
            "org.example.chaos-junk",
            Resp::json("{not json at all"),
        ),
        (
            "/huge",
            "org.example.chaos-huge",
            Resp::json(format!(
                r#"{{"metas":[],"pad":"{}"}}"#,
                "x".repeat(5 * 1024 * 1024)
            )),
        ),
        (
            "/loop",
            "org.example.chaos-loop",
            Resp::redirect("/loop/catalog/movie/top.json"),
        ),
        (
            // Duplicate rows + a malformed sibling in one payload.
            "/dup",
            "org.example.chaos-dup",
            Resp::json(catalog(&format!(
                "{0},{0},{1},null,{{\"id\":42}}",
                meta("tt0000003", "Dup Film"),
                meta("tt0000004", "Other Film")
            ))),
        ),
    ];
    for (prefix, id, resp) in &cases {
        install(&sim, &svc, prefix, id).await;
        sim.set(&format!("{prefix}/catalog/movie/top.json"), resp.clone());
    }

    let started = Instant::now();
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    let elapsed = started.elapsed();

    // Partial, never a failed screen: every addon gets exactly one
    // row; healthy/slow/dup rows carry entries, fault rows carry an
    // attributed error and no entries.
    assert_eq!(page.rows.len(), cases.len());
    assert_eq!(titles(&page).len(), 4, "good+slow+dup(2 unique)");
    for id in [
        "org.example.chaos-good",
        "org.example.chaos-slow",
        "org.example.chaos-dup",
    ] {
        assert!(row(&page, id).error.is_none(), "{id} must succeed");
    }
    assert_eq!(row(&page, "org.example.chaos-dup").entries.len(), 2);
    for id in [
        "org.example.chaos-down",
        "org.example.chaos-junk",
        "org.example.chaos-huge",
        "org.example.chaos-loop",
    ] {
        let r = row(&page, id);
        assert!(r.error.is_some(), "{id} must be an error row");
        assert!(r.entries.is_empty(), "{id} error row has no entries");
    }
    assert_eq!(page.errors().len(), 4);
    // The 300 ms slow addon bounds the fan-out; nothing hangs.
    assert!(elapsed < Duration::from_secs(5), "elapsed {elapsed:?}");
    // Redirect loop was bounded, not followed forever.
    assert!(
        sim.hits("/loop/catalog") <= 7,
        "loop hits {}",
        sim.hits("/loop/catalog")
    );
}

// ---------------------------------------------------------------------
// Slow / timeout: partial results, then recovery (fallback leg)
// ---------------------------------------------------------------------

#[tokio::test]
async fn slow_addon_times_out_partial_results_then_recovers() {
    let sim = Sim::start();
    let svc = service_with(MetadataServiceConfig {
        catalog_ttl: Duration::ZERO,
        stream_ttl: Duration::ZERO,
        catalog_timeout: Duration::from_millis(400),
        stream_timeout: Duration::from_secs(3),
        ..MetadataServiceConfig::default()
    });
    install(&sim, &svc, "/fast", "org.example.chaos-fast").await;
    install(&sim, &svc, "/slow", "org.example.chaos-tardy").await;
    sim.set(
        "/fast/catalog/movie/top.json",
        Resp::json(catalog(&meta("tt0000001", "Fast Film"))),
    );
    // 4x the catalog deadline: must degrade to an error row while the
    // fast addon's row is preserved (timeout partial results).
    sim.set(
        "/slow/catalog/movie/top.json",
        Resp::json(catalog(&meta("tt0000002", "Tardy Film"))).delayed(Duration::from_millis(1600)),
    );
    let started = Instant::now();
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(1200),
        "catalog deadline bounds latency: {:?}",
        started.elapsed()
    );
    assert_eq!(titles(&page), ["Fast Film"]);
    assert!(row(&page, "org.example.chaos-tardy").error.is_some());

    // Search over the same fault reports Partial (not Empty, not
    // TotalFailure) with the failure attributed and retryable.
    sim.set(
        "/fast/catalog/movie/top/search=Film.json",
        Resp::json(catalog(&meta("tt0000001", "Fast Film"))),
    );
    sim.set(
        "/slow/catalog/movie/top/search=Film.json",
        Resp::json(catalog(&meta("tt0000002", "Tardy Film"))).delayed(Duration::from_millis(1600)),
    );
    let report = svc.search_report("Film", None).await.unwrap();
    assert_eq!(report.outcome, SearchOutcome::Partial);
    assert!(report.is_partial() && report.retryable());
    assert_eq!(report.entries.len(), 1);
    assert_eq!(report.failures.len(), 1);
    assert_eq!(report.failures[0].addon_id, "org.example.chaos-tardy");

    // Streams soft deadline: fast stream paints, slow addon is
    // Pending (partial), not an error and not a hang.
    sim.set(
        "/fast/stream/movie/tt0000001.json",
        Resp::json(r#"{"streams":[{"url":"https://cdn.example.org/fast.mkv"}]}"#),
    );
    sim.set(
        "/slow/stream/movie/tt0000001.json",
        Resp::json(r#"{"streams":[{"url":"https://cdn.example.org/slow.mkv"}]}"#)
            .delayed(Duration::from_millis(1200)),
    );
    let started = Instant::now();
    let partial = svc
        .streams_partial(
            &StreamRequest::new(MediaKind::Movie, "tt0000001"),
            Duration::from_millis(200),
        )
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_millis(900));
    assert!(partial.is_partial());
    assert_eq!(partial.pending().count(), 1);
    assert_eq!(partial.streams.len(), 1);
    assert_eq!(partial.streams[0].addon_id, "org.example.chaos-fast");

    // Fallback after failure: the tardy addon recovers (route flips
    // healthy); the earlier timeout was not cached/pinned, so both
    // catalog and full stream resolution now succeed completely.
    sim.set(
        "/slow/catalog/movie/top.json",
        Resp::json(catalog(&meta("tt0000002", "Tardy Film"))),
    );
    sim.set(
        "/slow/stream/movie/tt0000001.json",
        Resp::json(r#"{"streams":[{"url":"https://cdn.example.org/slow.mkv"}]}"#),
    );
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(page.errors().len(), 0);
    assert_eq!(titles(&page).len(), 2);
    let full = svc
        .streams(&StreamRequest::new(MediaKind::Movie, "tt0000001"))
        .await
        .unwrap();
    assert!(!full.is_partial());
    assert_eq!(full.streams.len(), 2);
    assert_eq!(full.failures().count(), 0);
}

// ---------------------------------------------------------------------
// Malformed JSON matrix + recovery
// ---------------------------------------------------------------------

#[tokio::test]
async fn malformed_json_matrix_degrades_per_addon_and_recovers() {
    let sim = Sim::start();
    let svc = service();
    install(&sim, &svc, "/good", "org.example.chaos-good").await;
    install(&sim, &svc, "/bad", "org.example.chaos-bad").await;
    sim.set(
        "/good/catalog/movie/top.json",
        Resp::json(catalog(&meta("tt0000001", "Good Film"))),
    );

    let deep_nesting = format!("{{\"metas\":{}{}}}", "[".repeat(500), "]".repeat(500));
    let bodies: Vec<(&str, Resp)> = vec![
        ("truncated", Resp::json(r#"{"metas":[{"id":"tt1""#)),
        ("empty", Resp::json("")),
        ("whitespace", Resp::json("  \n\t ")),
        (
            "html-200",
            Resp::bytes("text/html", b"<html>captive portal</html>".to_vec()),
        ),
        ("wrong-shape-object", Resp::json(r#"{"metas":{}}"#)),
        ("wrong-shape-array", Resp::json(r#"[]"#)),
        ("null-metas", Resp::json(r#"{"metas":null}"#)),
        (
            "invalid-utf8",
            Resp::bytes("application/json", vec![0xff, 0xfe, 0x7b, 0x7d]),
        ),
        ("deep-nesting", Resp::json(deep_nesting)),
        ("trailing-garbage", Resp::json(r#"{"metas":[]} garbage"#)),
    ];
    for (label, resp) in bodies {
        sim.set("/bad/catalog/movie/top.json", resp);
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(
            titles(&page),
            ["Good Film"],
            "{label}: good addon unaffected"
        );
        let error = row(&page, "org.example.chaos-bad")
            .error
            .as_deref()
            .unwrap_or_else(|| panic!("{label}: bad addon is an error row"));
        assert!(
            !error.contains("temporarily skipped"),
            "{label}: body was actually fetched, not health-gated: {error}"
        );
        // Team 14b health gate: >=3 consecutive failures degrades
        // an addon and fan-out skips it for a 300 s cooldown, so
        // without clearing the streak the later bodies in this
        // matrix would never be fetched and would pass vacuously
        // as degraded-skip rows (and the recovery legs below
        // could not succeed until the cooldown/probe). A manual
        // refresh is the documented always-probe recovery path
        // and its manifest is still healthy, so it clears the
        // streak between cases; every body is really exercised.
        svc.refresh_extension("org.example.chaos-bad")
            .await
            .unwrap();
    }

    // Tolerated mislabeling (documented transport behavior): a UTF-8
    // BOM and a generic content type still parse.
    let mut bom = b"\xef\xbb\xbf".to_vec();
    bom.extend_from_slice(catalog(&meta("tt0000009", "Bom Film")).as_bytes());
    sim.set(
        "/bad/catalog/movie/top.json",
        Resp::bytes("text/plain", bom),
    );
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert!(row(&page, "org.example.chaos-bad").error.is_none());
    assert!(titles(&page).contains(&"Bom Film"));

    // Recovery: after the whole matrix the same addon serves a clean
    // payload and is believed again (no sticky failure state).
    sim.set(
        "/bad/catalog/movie/top.json",
        Resp::json(catalog(&meta("tt0000010", "Recovered Film"))),
    );
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(page.errors().len(), 0);
    assert!(titles(&page).contains(&"Recovered Film"));
}

// ---------------------------------------------------------------------
// Oversized: declared, streamed, and count caps
// ---------------------------------------------------------------------

#[tokio::test]
async fn oversized_matrix_declared_streamed_and_count_caps() {
    let sim = Sim::start();
    let svc = service();
    install(&sim, &svc, "/good", "org.example.chaos-good").await;
    install(&sim, &svc, "/big", "org.example.chaos-big").await;
    sim.set(
        "/good/catalog/movie/top.json",
        Resp::json(catalog(&meta("tt0000001", "Good Film"))),
    );

    // (a) Declared content-length over the 4 MiB cap: refused from
    // the header, body never needed.
    sim.set(
        "/big/catalog/movie/top.json",
        Resp::json(catalog("")).mode(Mode::DeclaredLength(64 * 1024 * 1024)),
    );
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(titles(&page), ["Good Film"]);
    assert!(row(&page, "org.example.chaos-big").error.is_some());

    // (b) Chunked (no declared length) body over the cap: refused
    // while streaming.
    let huge = format!(r#"{{"metas":[],"pad":"{}"}}"#, "x".repeat(5 * 1024 * 1024));
    sim.set(
        "/big/catalog/movie/top.json",
        Resp::json(huge).mode(Mode::Chunked),
    );
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(titles(&page), ["Good Film"]);
    assert!(row(&page, "org.example.chaos-big").error.is_some());

    // (c) Count cap: 1,500 unique metas salvage to at most the
    // 1,000-entry catalog cap instead of retaining everything.
    let metas: Vec<String> = (0..1500)
        .map(|i| meta(&format!("tt{i:07}"), &format!("Film {i}")))
        .collect();
    sim.set(
        "/big/catalog/movie/top.json",
        Resp::json(catalog(&metas.join(","))),
    );
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    let big = row(&page, "org.example.chaos-big");
    assert!(big.error.is_none(), "salvage, not failure: {:?}", big.error);
    assert_eq!(big.entries.len(), 1000, "catalog metas cap");

    // (d) Stream count cap: 600 streams → 500 accepted, 100 counted
    // OverCap (not misreported as malformed).
    let streams: Vec<String> = (0..600)
        .map(|i| format!(r#"{{"url":"https://cdn.example.org/m{i}.mkv"}}"#))
        .collect();
    sim.set(
        "/big/stream/movie/tt0000001.json",
        Resp::json(format!(r#"{{"streams":[{}]}}"#, streams.join(","))),
    );
    sim.set(
        "/good/stream/movie/tt0000001.json",
        Resp::json(r#"{"streams":[]}"#),
    );
    let resolution = svc
        .streams(&StreamRequest::new(MediaKind::Movie, "tt0000001"))
        .await
        .unwrap();
    assert_eq!(resolution.streams.len(), 500);
    let outcome = resolution
        .outcomes
        .iter()
        .find(|o| o.addon_id == "org.example.chaos-big")
        .unwrap();
    assert_eq!(outcome.returned, 600);
    assert_eq!(outcome.accepted, 500);
    assert_eq!(
        outcome
            .unsupported
            .iter()
            .find(|u| u.reason == UnsupportedStreamReason::OverCap)
            .map(|u| u.count),
        Some(100)
    );
}

// ---------------------------------------------------------------------
// Duplicates: catalog rows, search merge, streams
// ---------------------------------------------------------------------

#[tokio::test]
async fn duplicate_streams_and_catalog_rows_deduped_with_attribution() {
    let sim = Sim::start();
    let svc = service();
    install(&sim, &svc, "/a", "org.example.chaos-a").await;
    install(&sim, &svc, "/b", "org.example.chaos-b").await;

    // Same title three times in one row + once from the other addon.
    let dup = meta("tt0000001", "Same Film");
    sim.set(
        "/a/catalog/movie/top.json",
        Resp::json(catalog(&format!("{dup},{dup},{dup}"))),
    );
    sim.set("/b/catalog/movie/top.json", Resp::json(catalog(&dup)));
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(row(&page, "org.example.chaos-a").entries.len(), 1);
    assert_eq!(row(&page, "org.example.chaos-b").entries.len(), 1);

    // Search merges across addons: one entry, not two.
    sim.set(
        "/a/catalog/movie/top/search=Same.json",
        Resp::json(catalog(&dup)),
    );
    sim.set(
        "/b/catalog/movie/top/search=Same.json",
        Resp::json(catalog(&dup)),
    );
    let results = svc.search("Same", None).await.unwrap();
    assert_eq!(results.entries.len(), 1);
    assert!(results.errors.is_empty());

    // Identical stream URL from both addons (and twice from A):
    // one resolved stream, duplicates counted, second source
    // attributed in also_from rather than silently dropped.
    sim.set(
        "/a/stream/movie/tt0000001.json",
        Resp::json(
            r#"{"streams":[
                {"url":"https://cdn.example.org/same.mkv","name":"A copy"},
                {"url":"https://cdn.example.org/same.mkv","name":"A again"},
                {"url":"https://cdn.example.org/unique.mkv"}]}"#,
        ),
    );
    sim.set(
        "/b/stream/movie/tt0000001.json",
        Resp::json(r#"{"streams":[{"url":"https://cdn.example.org/same.mkv"}]}"#),
    );
    let resolution = svc
        .streams(&StreamRequest::new(MediaKind::Movie, "tt0000001"))
        .await
        .unwrap();
    assert_eq!(resolution.streams.len(), 2);
    assert_eq!(resolution.duplicates_removed, 2);
    let same = resolution
        .streams
        .iter()
        .find(|s| s.url.as_str().ends_with("same.mkv"))
        .unwrap();
    assert_eq!(same.addon_id, "org.example.chaos-a");
    assert_eq!(same.also_from, ["org.example.chaos-b"]);
}

// ---------------------------------------------------------------------
// Invalid URLs in streams / subtitles / artwork
// ---------------------------------------------------------------------

#[tokio::test]
async fn invalid_urls_filtered_everywhere_valid_siblings_survive() {
    let sim = Sim::start();
    let svc = service();
    install(&sim, &svc, "/a", "org.example.chaos-urls").await;

    sim.set(
        "/a/stream/movie/tt0000001.json",
        Resp::json(
            r#"{"streams":[
                {"url":"https://cdn.example.org/good.mkv"},
                {"url":"ftp://cdn.example.org/movie.mkv"},
                {"url":"file:///etc/passwd"},
                {"url":"data:video/mp4;base64,AAAA"},
                {"url":"javascript:alert(1)"},
                {"url":"http://cdn.example.org/plaintext.mkv"},
                {"url":"https://127.0.0.1/movie.mkv"},
                {"url":"https://169.254.169.254/latest/meta-data"},
                {"url":"https://192.168.1.10/movie.mkv"},
                {"url":"https://user:pass@cdn.example.org/movie.mkv"},
                {"url":"//cdn.example.org/protocol-relative.mkv"},
                {"url":"not a url"},
                {"url":""},
                {},
                {"infoHash":"abc123"},
                {"ytId":"dQw4w9WgXcQ"},
                {"url":"https://127.0.0.1/broken.mkv",
                 "externalUrl":"https://example.org/watch"}]}"#,
        ),
    );
    let resolution = svc
        .streams(&StreamRequest::new(MediaKind::Movie, "tt0000001"))
        .await
        .unwrap();
    // Exactly one playable stream survives; the external fallthrough
    // is counted, not returned as playable.
    assert_eq!(resolution.streams.len(), 1);
    assert_eq!(
        resolution.streams[0].url.as_str(),
        "https://cdn.example.org/good.mkv"
    );
    let outcome = &resolution.outcomes[0];
    assert_eq!(outcome.status, AddonOutcomeStatus::Ok);
    assert_eq!(outcome.accepted, 1);
    let count = |reason: UnsupportedStreamReason| {
        outcome
            .unsupported
            .iter()
            .find(|u| u.reason == reason)
            .map_or(0, |u| u.count)
    };
    assert!(
        count(UnsupportedStreamReason::UnsupportedScheme) >= 3,
        "{outcome:?}"
    );
    assert!(
        count(UnsupportedStreamReason::EgressRefused) >= 4,
        "{outcome:?}"
    );
    assert_eq!(count(UnsupportedStreamReason::ExternalLink), 1);
    assert_eq!(count(UnsupportedStreamReason::Torrent), 1);
    assert_eq!(count(UnsupportedStreamReason::YouTube), 1);
    assert_eq!(
        outcome.accepted + outcome.unsupported_total(),
        outcome.returned,
        "every returned stream is accounted for"
    );

    // Subtitles: same gate.
    sim.set(
        // `videoID` extra is always sent (Team 13b).
        "/a/subtitles/movie/tt0000001/videoID=tt0000001.json",
        Resp::json(
            r#"{"subtitles":[
                {"id":"1","url":"https://cdn.example.org/en.srt","lang":"eng"},
                {"id":"2","url":"https://127.0.0.1/ar.srt","lang":"ara"},
                {"id":"3","url":"file:///etc/passwd","lang":"ara"},
                {"id":"4","url":"","lang":"ara"}]}"#,
        ),
    );
    let subs = svc
        .subtitles(&SubtitleRequest::new(MediaKind::Movie, "tt0000001"))
        .await
        .unwrap();
    assert_eq!(subs.subtitles.len(), 1);
    assert_eq!(subs.subtitles[0].lang, "eng");

    // Catalog artwork is layered: mapping drops non-http(s) /
    // credentialed shapes, but an http(s)-shaped loopback URL is
    // retained as a string and refused at fetch time by the image
    // cache's egress gate (documented in addon.rs `is_http_url`).
    // Assert both layers; the item itself survives either way.
    let bg_url = sim.url("/bg.jpg");
    sim.set("/bg.jpg", Resp::status(200));
    sim.set(
        "/a/catalog/movie/top.json",
        Resp::json(catalog(&format!(
            r#"{{"id":"tt0000001","type":"movie","name":"Poster Film",
                "poster":"file:///etc/passwd",
                "background":"{bg_url}"}},
               {{"id":"tt0000002","type":"movie","name":"Good Poster",
                "poster":"https://cdn.example.org/p.jpg"}}"#
        ))),
    );
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    let entries: Vec<_> = page.entries().collect();
    assert_eq!(entries.len(), 2);
    let hostile = entries
        .iter()
        .find(|e| e.item.title == "Poster Film")
        .unwrap();
    assert!(
        hostile.item.poster_url.is_none(),
        "file:// poster dropped: {:?}",
        hostile.item.poster_url
    );
    let backdrop = hostile.item.backdrop_url.clone().expect("shape retained");
    let dir = std::env::temp_dir().join(format!(
        "cinema-chaos-artwork-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let cache = ImageCache::new(&dir).unwrap();
    assert!(
        cache.fetch(&backdrop).await.is_err(),
        "loopback backdrop refused at fetch time"
    );
    assert_eq!(sim.hits("/bg.jpg"), 0, "artwork victim never dialed");
    let _ = std::fs::remove_dir_all(&dir);
    let good = entries
        .iter()
        .find(|e| e.item.title == "Good Poster")
        .unwrap();
    assert_eq!(
        good.item.poster_url.as_deref(),
        Some("https://cdn.example.org/p.jpg")
    );
}

// ---------------------------------------------------------------------
// Redirect abuse
// ---------------------------------------------------------------------

#[tokio::test]
async fn redirect_abuse_matrix_bounded_and_victim_never_dialed() {
    let victim = Sim::start();
    victim.set("/admin/delete", Resp::json(r#"{"pwned":true}"#));
    let sim = Sim::start();
    let svc = service();
    install(&sim, &svc, "/good", "org.example.chaos-good").await;
    install(&sim, &svc, "/redir", "org.example.chaos-redir").await;
    sim.set(
        "/good/catalog/movie/top.json",
        Resp::json(catalog(&meta("tt0000001", "Good Film"))),
    );

    // Same-origin chain inside the cap is legitimate and works.
    sim.set("/redir/step2.json", Resp::redirect("/redir/step3.json"));
    sim.set(
        "/redir/step3.json",
        Resp::json(catalog(&meta("tt0000002", "Redirected Film"))),
    );
    sim.set(
        "/redir/catalog/movie/top.json",
        Resp::redirect("/redir/step2.json"),
    );
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert!(titles(&page).contains(&"Redirected Film"));

    // Abuse shapes: each must become the redir addon's error row
    // while the good addon keeps serving.
    let abuse: Vec<(&str, Resp)> = vec![
        ("self-loop", Resp::redirect("/redir/catalog/movie/top.json")),
        (
            "cross-origin-victim",
            Resp::redirect(victim.url("/admin/delete")),
        ),
        (
            "to-metadata",
            Resp::redirect("https://169.254.169.254/latest/meta-data"),
        ),
        ("to-lan", Resp::redirect("http://192.168.1.1/admin")),
        (
            "credentialed",
            Resp::redirect(format!("http://user:pass@{}/admin/delete", victim.addr)),
        ),
        ("to-file-scheme", Resp::redirect("file:///etc/passwd")),
        (
            "missing-location-target",
            Resp::redirect("/redir/does-not-exist.json"),
        ),
    ];
    for (label, resp) in abuse {
        sim.set("/redir/catalog/movie/top.json", resp);
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(titles(&page), ["Good Film"], "{label}");
        assert!(
            row(&page, "org.example.chaos-redir").error.is_some(),
            "{label}: error row"
        );
    }

    // Chain longer than MAX_REDIRECTS (5): bounded, error row.
    for i in 0..8 {
        sim.set(
            &format!("/redir/chain{i}.json"),
            Resp::redirect(format!("/redir/chain{}.json", i + 1)),
        );
    }
    sim.set(
        "/redir/chain8.json",
        Resp::json(catalog(&meta("tt0000003", "Too Far"))),
    );
    sim.set(
        "/redir/catalog/movie/top.json",
        Resp::redirect("/redir/chain0.json"),
    );
    let before = sim.hits("/redir/chain");
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(titles(&page), ["Good Film"]);
    assert!(row(&page, "org.example.chaos-redir").error.is_some());
    assert!(
        sim.hits("/redir/chain") - before <= 7,
        "chain hops bounded: {}",
        sim.hits("/redir/chain") - before
    );

    assert_eq!(victim.total_hits(), 0, "redirect victim was dialed");
}

// ---------------------------------------------------------------------
// Unavailable / truncated transport + flapping recovery
// ---------------------------------------------------------------------

#[tokio::test]
async fn unavailable_and_truncated_transport_degrade_and_flap_recovers() {
    let sim = Sim::start();
    let svc = service_with(MetadataServiceConfig {
        catalog_ttl: Duration::ZERO,
        catalog_timeout: Duration::from_millis(600),
        ..MetadataServiceConfig::default()
    });
    install(&sim, &svc, "/good", "org.example.chaos-good").await;
    install(&sim, &svc, "/flaky", "org.example.chaos-flaky").await;
    sim.set(
        "/good/catalog/movie/top.json",
        Resp::json(catalog(&meta("tt0000001", "Good Film"))),
    );

    let faults: Vec<(&str, Resp)> = vec![
        ("http-500", Resp::status(500)),
        ("http-503", Resp::status(503)),
        ("http-429", Resp::status(429)),
        ("http-404", Resp::status(404)),
        ("connection-drop", Resp::json("").mode(Mode::Drop)),
        (
            "truncated-body",
            Resp::json(catalog(&meta("tt0000002", "Cut Film"))).mode(Mode::Truncate),
        ),
        (
            // Headers + half the body, then a drip far past the
            // catalog deadline.
            "slow-drip-body",
            Resp::json(catalog(&meta("tt0000002", "Drip Film"))).drip(Duration::from_millis(2500)),
        ),
    ];
    for (label, resp) in faults {
        sim.set("/flaky/catalog/movie/top.json", resp);
        let started = Instant::now();
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert_eq!(titles(&page), ["Good Film"], "{label}");
        let error = row(&page, "org.example.chaos-flaky")
            .error
            .as_deref()
            .unwrap_or_else(|| panic!("{label}: error row"));
        assert!(
            !error.contains("temporarily skipped"),
            "{label}: fault was actually fetched, not health-gated: {error}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{label}: bounded latency {:?}",
            started.elapsed()
        );
        // As in the malformed matrix: clear the Team 14b health
        // streak via the manual-refresh probe between faults, or
        // faults after the third would be skipped unfetched and
        // the flapping leg below would start degraded (300 s
        // cooldown) instead of reflecting current addon state.
        svc.refresh_extension("org.example.chaos-flaky")
            .await
            .unwrap();
    }

    // Deterministic flapping: fail, succeed, fail, succeed — each
    // call reflects the addon's current state; no sticky error and
    // no sticky success (TTL zero). The failing leg serves 503
    // twice: the fan-out's single transient retry absorbs a lone
    // gateway fault, so one 503 is a recovery, not a failure.
    sim.set_sequence(
        "/flaky/catalog/movie/top.json",
        vec![
            Resp::status(503),
            Resp::status(503),
            Resp::json(catalog(&meta("tt0000002", "Flap Film"))),
            Resp::json("{broken"),
            Resp::json(catalog(&meta("tt0000002", "Flap Film"))),
        ],
    );
    let mut seen = Vec::new();
    for _ in 0..4 {
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        seen.push(row(&page, "org.example.chaos-flaky").error.is_none());
        assert!(titles(&page).contains(&"Good Film"));
    }
    assert_eq!(seen, [false, true, false, true]);
}

// ---------------------------------------------------------------------
// Stale fallback after failure, then fresh recovery
// ---------------------------------------------------------------------

#[tokio::test]
async fn stale_fallback_after_failure_then_fresh_recovery() {
    let sim = Sim::start();
    let svc = service_with(MetadataServiceConfig {
        // 1 s freshness: long enough to cache, short enough to go
        // stale inside the test.
        catalog_ttl: Duration::from_secs(1),
        ..MetadataServiceConfig::default()
    });
    install(&sim, &svc, "/a", "org.example.chaos-stale").await;
    sim.set(
        "/a/catalog/movie/top.json",
        Resp::json(catalog(&meta("tt0000001", "Cached Film"))),
    );
    let report = svc.catalogs_report(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(report.freshness, [CacheFreshness::Live]);
    assert_eq!(titles(&report.page), ["Cached Film"]);

    // Past freshness, addon now down: the stale copy is served and
    // labelled stale — fallback after failure, not an error screen.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    sim.set("/a/catalog/movie/top.json", Resp::status(503));
    let report = svc.catalogs_report(&CatalogQuery::browse()).await.unwrap();
    assert!(
        matches!(report.freshness[0], CacheFreshness::StaleCache { .. }),
        "stale-labelled: {:?}",
        report.freshness
    );
    assert_eq!(titles(&report.page), ["Cached Film"]);
    assert!(report.page.rows[0].from_cache);
    assert!(report.page.rows[0].error.is_none());

    // Addon recovers with new data: live again, stale copy replaced.
    sim.set(
        "/a/catalog/movie/top.json",
        Resp::json(catalog(&meta("tt0000002", "Fresh Film"))),
    );
    let report = svc.catalogs_report(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(report.freshness, [CacheFreshness::Live]);
    assert_eq!(titles(&report.page), ["Fresh Film"]);
}

// ---------------------------------------------------------------------
// Install-time chaos: bad manifests refused, nothing half-installed
// ---------------------------------------------------------------------

#[tokio::test]
async fn install_time_chaos_refused_then_same_url_recovers() {
    let sim = Sim::start();
    let svc = service();
    let url = sim.url("/x/manifest.json");

    let faults: Vec<(&str, Resp)> = vec![
        ("malformed", Resp::json("{oops")),
        ("wrong-shape", Resp::json(r#"{"id":"org.example.chaos-x"}"#)),
        ("http-503", Resp::status(503)),
        ("connection-drop", Resp::json("").mode(Mode::Drop)),
        ("redirect-loop", Resp::redirect("/x/manifest.json")),
        (
            "oversized",
            Resp::json(format!(
                r#"{{"id":"org.example.chaos-x","version":"1","name":"{}",
                    "resources":["catalog"],"types":["movie"]}}"#,
                "x".repeat(5 * 1024 * 1024)
            )),
        ),
        (
            // Valid JSON, invalid manifest: duplicate catalogs.
            "duplicate-catalogs",
            Resp::json(
                r#"{"id":"org.example.chaos-x","version":"1","name":"X",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top"},
                                {"type":"movie","id":"top"}]}"#,
            ),
        ),
    ];
    for (label, resp) in faults {
        sim.set("/x/manifest.json", resp);
        assert!(
            svc.install_extension(&url).await.is_err(),
            "{label}: install must be refused"
        );
        assert_eq!(
            svc.list_extensions().unwrap().len(),
            0,
            "{label}: nothing half-installed"
        );
    }

    // Same URL, now healthy: installs cleanly (failure not sticky),
    // and reinstalling the identical manifest converges to one record.
    sim.set(
        "/x/manifest.json",
        Resp::json(manifest("org.example.chaos-x")),
    );
    svc.install_extension(&url).await.unwrap();
    svc.install_extension(&url).await.unwrap();
    let extensions = svc.list_extensions().unwrap();
    assert_eq!(extensions.len(), 1);
    assert_eq!(extensions[0].id(), "org.example.chaos-x");
}

// ---------------------------------------------------------------------
// Transient retry/backoff: one bounded retry, never a storm
// ---------------------------------------------------------------------

#[tokio::test]
async fn transient_retry_recovers_once_and_never_retries_429_500_malformed() {
    let sim = Sim::start();
    let svc = service();
    install(&sim, &svc, "/flaky", "org.example.chaos-retry").await;
    let path = "/flaky/catalog/movie/top.json";
    let ok = || Resp::json(catalog(&meta("tt0000001", "Retry Film")));

    // Gateway fault then healthy: the single retry absorbs the
    // flap inside the same fan-out — live row, exactly 2 hits,
    // and health records a success (no failure streak for a flap
    // the user never saw).
    sim.set_sequence(path, vec![Resp::status(503), ok()]);
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(titles(&page), ["Retry Film"]);
    assert_eq!(sim.hits(path), 2, "one retry, not a storm");
    let health = svc
        .extension_health("org.example.chaos-retry")
        .unwrap()
        .unwrap();
    assert!(health.is_healthy(), "{health:?}");
    assert_eq!(health.consecutive_failures, 0);

    // Persistent gateway fault: retry also fails -> error row,
    // exactly one extra hit, one recorded failure for the fan-out.
    sim.set(path, Resp::status(504));
    let before = sim.hits(path);
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert!(row(&page, "org.example.chaos-retry").error.is_some());
    assert_eq!(sim.hits(path) - before, 2, "attempt + one retry");
    assert_eq!(
        svc.extension_health("org.example.chaos-retry")
            .unwrap()
            .unwrap()
            .consecutive_failures,
        1
    );

    // Never retried: 429 (rate-limit — re-asking instantly is the
    // opposite of backoff), 500 (addon answered), malformed JSON
    // (same bytes would fail again). Each would succeed on a
    // second hit if retried; each must stay an error row at 1 hit.
    for (label, fault) in [
        ("http-429", Resp::status(429)),
        ("http-500", Resp::status(500)),
        ("malformed", Resp::json("{broken")),
    ] {
        sim.set_sequence(path, vec![fault, ok()]);
        let before = sim.hits(path);
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        assert!(
            row(&page, "org.example.chaos-retry").error.is_some(),
            "{label} must not be retried into success"
        );
        assert_eq!(sim.hits(path) - before, 1, "{label}: exactly one hit");
        // Clear the health streak so later legs are fetched, not
        // degraded-skipped.
        svc.refresh_extension("org.example.chaos-retry")
            .await
            .unwrap();
    }

    // Connection drop (transport fault) then healthy: retried.
    sim.set_sequence(path, vec![Resp::json("").mode(Mode::Drop), ok()]);
    let before = sim.hits(path);
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(titles(&page), ["Retry Film"], "drop absorbed by retry");
    assert_eq!(sim.hits(path) - before, 2);

    // Stream fan-out shares the policy: 502 then healthy streams.
    sim.set_sequence(
        "/flaky/stream/movie/tt0000001.json",
        vec![
            Resp::status(502),
            Resp::json(r#"{"streams":[{"url":"https://cdn.example.org/retry.mkv"}]}"#),
        ],
    );
    let resolution = svc
        .streams(&StreamRequest::new(MediaKind::Movie, "tt0000001"))
        .await
        .unwrap();
    assert_eq!(resolution.streams.len(), 1);
    assert_eq!(resolution.failures().count(), 0);
    assert_eq!(sim.hits("/flaky/stream/"), 2);
}

// ---------------------------------------------------------------------
// Catalog paint-early: soft deadline, pending named, stale paints
// ---------------------------------------------------------------------

#[tokio::test]
async fn catalog_partial_paints_fast_rows_and_names_slow_pending() {
    let sim = Sim::start();
    let svc = service();
    install(&sim, &svc, "/fast", "org.example.chaos-paint-fast").await;
    install(&sim, &svc, "/slow", "org.example.chaos-paint-slow").await;
    sim.set(
        "/fast/catalog/movie/top.json",
        Resp::json(catalog(&meta("tt0000001", "Fast Film"))),
    );
    sim.set(
        "/slow/catalog/movie/top.json",
        Resp::json(catalog(&meta("tt0000002", "Slow Film"))).delayed(Duration::from_millis(900)),
    );

    let started = Instant::now();
    let partial = svc
        .catalogs_partial(&CatalogQuery::browse(), Duration::from_millis(200))
        .await
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(700),
        "soft deadline held Home: {:?}",
        started.elapsed()
    );
    assert!(partial.is_partial());
    assert_eq!(
        titles(&partial.report.page),
        ["Fast Film"],
        "fast row paints"
    );
    let pending: Vec<&str> = partial.pending().map(|r| r.addon_id.as_str()).collect();
    assert_eq!(pending, ["org.example.chaos-paint-slow"]);
    assert_eq!(
        partial.pending().next().unwrap().error.as_deref(),
        Some("still loading"),
        "pending is named, not a failure"
    );
    // Pending records no health outcome: the addon may yet answer.
    assert!(svc
        .extension_health("org.example.chaos-paint-slow")
        .unwrap()
        .is_none());

    // The complete re-query lands both rows (abandoned fetch was
    // not cached/pinned) and clears partiality.
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(page.errors().len(), 0);
    assert_eq!(titles(&page).len(), 2);
}

#[tokio::test]
async fn catalog_partial_paints_stale_copy_for_pending_row_offline() {
    let sim = Sim::start();
    let svc = service_with(MetadataServiceConfig {
        catalog_ttl: Duration::from_secs(1),
        ..MetadataServiceConfig::default()
    });
    install(&sim, &svc, "/a", "org.example.chaos-paint-stale").await;
    sim.set(
        "/a/catalog/movie/top.json",
        Resp::json(catalog(&meta("tt0000001", "Cached Film"))),
    );
    svc.catalogs(&CatalogQuery::browse()).await.unwrap();

    // Past freshness and the addon now hangs: paint-early must
    // show the stale copy instantly (labelled stale, row pending),
    // never an empty Home while waiting on a dead addon.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    sim.set(
        "/a/catalog/movie/top.json",
        Resp::json(catalog(&meta("tt0000002", "New Film"))).delayed(Duration::from_millis(900)),
    );
    let started = Instant::now();
    let partial = svc
        .catalogs_partial(&CatalogQuery::browse(), Duration::from_millis(200))
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_millis(700));
    assert!(partial.is_partial());
    assert_eq!(titles(&partial.report.page), ["Cached Film"]);
    assert!(partial.report.page.rows[0].from_cache);
    assert!(partial.report.page.rows[0].error.is_none());
    assert!(partial.report.freshness[0].is_stale());
}
