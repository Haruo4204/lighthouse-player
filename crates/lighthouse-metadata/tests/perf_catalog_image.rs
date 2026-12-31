//! Ignored perf harness for catalog/meta/artwork fetch paths (W7).
//! Run: cargo test --release -p lighthouse-metadata --test perf_catalog_image -- --ignored --nocapture
//! Loopback fixture only; delays are artificial and stated per scenario.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lighthouse_metadata::{CatalogQuery, ImageCache, ImageCacheConfig, MetadataService};

struct Server {
    base: String,
    hits: Arc<Mutex<HashMap<String, usize>>>,
    cur: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
}

fn jpeg(len: usize) -> Vec<u8> {
    let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0];
    v.resize(len.max(16) - 2, 0xAB);
    v.extend_from_slice(&[0xFF, 0xD9]);
    v
}

impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
        let cur = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (h, c, p) = (hits.clone(), cur.clone(), peak.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let (h, c, p) = (h.clone(), c.clone(), p.clone());
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let text = String::from_utf8_lossy(&buf[..n]);
                    let path = text
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_owned();
                    *h.lock().unwrap().entry(path.clone()).or_default() += 1;
                    let now = c.fetch_add(1, Ordering::SeqCst) + 1;
                    p.fetch_max(now, Ordering::SeqCst);
                    let (ct, body, delay) = if path.ends_with("/manifest.json") {
                        (
                            "application/json",
                            br#"{"id":"org.example.perf","version":"1","name":"Perf Fixture","resources":["catalog","meta"],"types":["movie"],"idPrefixes":["tt"],"catalogs":[{"type":"movie","id":"top","name":"Top","extra":[{"name":"skip"}]}]}"#
                                .to_vec(),
                            Duration::ZERO,
                        )
                    } else if path.contains("/catalog/") {
                        let metas: Vec<String> = (0..100)
                            .map(|i| format!(
                                r#"{{"id":"tt{i:07}","type":"movie","name":"Fixture Film {i}","poster":"https://example.invalid/p{i}.jpg","description":"Invented fixture synopsis for perf measurement.","genres":["Drama"]}}"#
                            ))
                            .collect();
                        (
                            "application/json",
                            format!(r#"{{"metas":[{}]}}"#, metas.join(",")).into_bytes(),
                            Duration::from_millis(100),
                        )
                    } else if path.contains("/meta/") {
                        (
                            "application/json",
                            br#"{"meta":{"id":"tt0000001","type":"movie","name":"Fixture Film One","releaseInfo":"2001"}}"#
                                .to_vec(),
                            Duration::from_millis(100),
                        )
                    } else if path.starts_with("/img/slow") {
                        ("image/jpeg", jpeg(50_000), Duration::from_millis(100))
                    } else {
                        ("image/jpeg", jpeg(50_000), Duration::ZERO)
                    };
                    std::thread::sleep(delay);
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: {ct}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = s.write_all(head.as_bytes());
                    let _ = s.write_all(&body);
                    c.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Self {
            base,
            hits,
            cur,
            peak,
        }
    }
    fn hits_containing(&self, needle: &str) -> usize {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, _)| k.contains(needle))
            .map(|(_, v)| *v)
            .sum()
    }
    fn reset_peak(&self) {
        self.peak.store(0, Ordering::SeqCst);
        assert_eq!(self.cur.load(Ordering::SeqCst), 0);
    }
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("cinema-perf-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "perf harness; run explicitly in release"]
async fn perf_catalog_meta_image() {
    let server = Server::start();
    let svc = MetadataService::new(lighthouse_db::Database::open_in_memory().unwrap()).unwrap();
    svc.install_extension(&format!("{}/a", server.base))
        .await
        .unwrap();

    // 16 concurrent cold catalogs() (100ms fixture delay, 100 metas).
    let t = Instant::now();
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let svc = svc.clone();
        tasks.push(tokio::spawn(async move {
            svc.catalogs(&CatalogQuery::browse()).await.unwrap()
        }));
    }
    for task in tasks {
        assert_eq!(task.await.unwrap().rows[0].entries.len(), 100);
    }
    println!(
        "PERF catalog_cold_x16 wall={:?} catalog_hits={}",
        t.elapsed(),
        server.hits_containing("/catalog/")
    );

    // Warm cache-hit catalogs().
    let t = Instant::now();
    for _ in 0..100 {
        svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    }
    println!("PERF catalog_cache_hit_x100 wall={:?}", t.elapsed());

    // SWR first paint (cache-only, no network) x100.
    {
        let t = Instant::now();
        for _ in 0..100 {
            let page = svc.catalogs_cached(&CatalogQuery::browse()).await.unwrap();
            assert!(!page.is_partial());
        }
        println!("PERF catalog_swr_first_paint_x100 wall={:?}", t.elapsed());
    }

    // 16 concurrent cold details for the same title (100ms delay).
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    let entry = page.rows[0].entries[1].clone(); // tt0000001
    let t = Instant::now();
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let (svc, entry) = (svc.clone(), entry.clone());
        tasks.push(tokio::spawn(
            async move { svc.details(&entry).await.unwrap() },
        ));
    }
    for task in tasks {
        task.await.unwrap();
    }
    println!(
        "PERF details_cold_x16 wall={:?} meta_hits={}",
        t.elapsed(),
        server.hits_containing("/meta/")
    );

    // Artwork: 64 concurrent distinct slow (100ms, 50KB) downloads.
    let dir = temp_dir("img");
    let cache = Arc::new(
        ImageCache::with_config(
            &dir,
            ImageCacheConfig {
                allow_local_http: true,
                ..Default::default()
            },
        )
        .unwrap(),
    );
    server.reset_peak();
    let t = Instant::now();
    let mut tasks = Vec::new();
    for i in 0..64 {
        let (cache, url) = (cache.clone(), format!("{}/img/slow{i}.jpg", server.base));
        tasks.push(tokio::spawn(
            async move { cache.fetch(&url).await.unwrap() },
        ));
    }
    for task in tasks {
        task.await.unwrap();
    }
    println!(
        "PERF image_distinct_x64_100ms wall={:?} peak_server_concurrency={}",
        t.elapsed(),
        server.peak.load(Ordering::SeqCst)
    );

    // cached_path hit cost.
    let url = format!("{}/img/slow0.jpg", server.base);
    let t = Instant::now();
    for _ in 0..10_000 {
        assert!(cache.cached_path(&url).is_some());
    }
    println!("PERF image_cached_path_x10000 wall={:?}", t.elapsed());

    // Prune-scan cost: prefill 2000 cache-owned files, fetch 50 new.
    let dir2 = temp_dir("prune");
    for i in 0..2000u32 {
        std::fs::write(dir2.join(format!("{i:064x}.jpg")), jpeg(2048)).unwrap();
    }
    let cache2 = ImageCache::with_config(
        &dir2,
        ImageCacheConfig {
            allow_local_http: true,
            ..Default::default()
        },
    )
    .unwrap();
    let t = Instant::now();
    for i in 0..50 {
        cache2
            .fetch(&format!("{}/img/new{i}.jpg", server.base))
            .await
            .unwrap();
    }
    println!(
        "PERF image_fetch50_into_2000file_cache wall={:?} files={}",
        t.elapsed(),
        cache2.stats().unwrap().files
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}
