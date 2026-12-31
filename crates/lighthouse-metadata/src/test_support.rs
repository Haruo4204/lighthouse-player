//! Test-only fixture HTTP server: hand-rolled HTTP/1.1 on a loopback
//! `TcpListener`, serving a clearly-labeled *dev fixture* addon.
//!
//! No live network, no real provider: every payload below is invented
//! test data (`org.example.dev-fixture*`), served from 127.0.0.1 on an
//! ephemeral port. Routes are mutable so tests can simulate a manifest
//! upgrade or a failing addon, and every request path is recorded so
//! tests can assert cache hits (no second request) and extra-argument
//! pass-through (`skip=…`, `search=…` in the path).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Clone)]
pub struct FixtureResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
    /// Artificial response delay (default none), for tests that
    /// need concurrent requests to actually overlap in flight.
    pub delay: std::time::Duration,
}

impl FixtureResponse {
    pub fn json(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            content_type: "application/json",
            body: body.into().into_bytes(),
            delay: std::time::Duration::ZERO,
        }
    }
    pub fn status(status: u16) -> Self {
        Self {
            status,
            content_type: "text/plain",
            body: b"fixture error".to_vec(),
            delay: std::time::Duration::ZERO,
        }
    }
    pub fn bytes(content_type: &'static str, body: Vec<u8>) -> Self {
        Self {
            status: 200,
            content_type,
            body,
            delay: std::time::Duration::ZERO,
        }
    }

    pub fn with_delay(mut self, delay: std::time::Duration) -> Self {
        self.delay = delay;
        self
    }
}

type Routes = Arc<Mutex<HashMap<String, FixtureResponse>>>;

pub struct FixtureServer {
    pub base: String,
    routes: Routes,
    requests: Arc<Mutex<Vec<String>>>,
}

impl FixtureServer {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let routes: Routes = Arc::new(Mutex::new(HashMap::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        {
            let routes = routes.clone();
            let requests = requests.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    let routes = routes.clone();
                    let requests = requests.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::with_capacity(1024);
                        let mut chunk = [0u8; 1024];
                        // Read until end of headers; fixture requests have no body.
                        while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 64 * 1024 {
                            match socket.read(&mut chunk).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let text = String::from_utf8_lossy(&buf);
                        let path = text
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/")
                            .to_owned();
                        requests.lock().unwrap().push(path.clone());
                        // A route ending in `?` answers any query.
                        let any = path.split_once('?').map(|(p, _)| format!("{p}?"));
                        let response = {
                            let routes = routes.lock().unwrap();
                            routes.get(&path).or_else(|| routes.get(&any?)).cloned()
                        }
                        .unwrap_or_else(|| FixtureResponse::status(404));
                        if !response.delay.is_zero() {
                            tokio::time::sleep(response.delay).await;
                        }
                        let reason = match response.status {
                            200 => "OK",
                            404 => "Not Found",
                            500 => "Internal Server Error",
                            _ => "Fixture",
                        };
                        let head = format!(
                            "HTTP/1.1 {} {}\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            response.status,
                            reason,
                            response.content_type,
                            response.body.len()
                        );
                        let _ = socket.write_all(head.as_bytes()).await;
                        let _ = socket.write_all(&response.body).await;
                        let _ = socket.shutdown().await;
                    });
                }
            });
        }
        let server = Self {
            base: format!("http://{addr}"),
            routes,
            requests,
        };
        server.install_dev_fixture_addons();
        server
    }

    pub fn set_route(&self, path: &str, response: FixtureResponse) {
        self.routes
            .lock()
            .unwrap()
            .insert(path.to_owned(), response);
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// How many requests hit paths containing `needle`.
    pub fn hits(&self, needle: &str) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.contains(needle))
            .count()
    }

    pub fn request_paths(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    /// Three invented addons under `/a`, `/b`, `/broken`, plus bad
    /// manifests and image payloads. All data is fictional test data.
    fn install_dev_fixture_addons(&self) {
        // ---- Addon A: movies + series, browse/search/genre/skip ----
        self.set_route(
            "/a/manifest.json",
            FixtureResponse::json(manifest_a("1.0.0")),
        );
        self.set_route(
            "/a/catalog/movie/top.json",
            FixtureResponse::json(
                r#"{"metas":[
                  {"id":"tt0000001","type":"movie","name":"Fixture Film One","releaseInfo":"2001","imdbRating":"7.1","genres":["Drama"],"poster":"https://example.invalid/p1.jpg"},
                  {"id":"fixture:custom-9","type":"movie","name":"Fixture Custom Film","releaseInfo":"2002"},
                  {"id":"","type":"movie","name":""},
                  {"id":"tt0000003","type":"book","name":"Not A Movie"}
                ]}"#,
            ),
        );
        self.set_route(
            "/a/catalog/movie/top/skip=100.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"tt0000100","type":"movie","name":"Fixture Film Page Two"}]}"#,
            ),
        );
        self.set_route(
            "/a/catalog/movie/top/genre=Drama.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"tt0000001","type":"movie","name":"Fixture Film One","genres":["Drama"]}]}"#,
            ),
        );
        self.set_route(
            "/a/catalog/movie/search/search=fixture.json",
            FixtureResponse::json(
                r#"{"metas":[
                  {"id":"tt0000001","type":"movie","name":"Fixture Film One"},
                  {"id":"tt0000002","type":"movie","name":"Fixture Film Two"}
                ]}"#,
            ),
        );
        self.set_route(
            "/a/catalog/series/top.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"tt0000010","type":"series","name":"Fixture Show","releaseInfo":"2010-2012"}]}"#,
            ),
        );
        self.set_route(
            "/a/catalog/series/search/search=fixture.json",
            FixtureResponse::json(
                r#"{"metas":[{"id":"tt0000010","type":"series","name":"Fixture Show"}]}"#,
            ),
        );
        self.set_route(
            "/a/meta/series/tt0000010.json",
            FixtureResponse::json(
                r#"{"meta":{"id":"tt0000010","type":"series","name":"Fixture Show",
                  "releaseInfo":"2010-2012","imdbRating":"8.0","genres":["Comedy"],
                  "videos":[
                    {"id":"tt0000010:2:1","title":"Season Two Opener","season":2,"episode":1},
                    {"id":"tt0000010:1:1","title":"Pilot","season":1,"episode":1,"released":"2010-01-01T00:00:00.000Z"},
                    {"id":"tt0000010:1:2","title":"Second Episode"}
                  ]}}"#,
            ),
        );
        self.set_route(
            "/a/meta/movie/tt0000001.json",
            FixtureResponse::json(
                r#"{"meta":{"id":"tt0000001","type":"movie","name":"Fixture Film One","releaseInfo":"2001"}}"#,
            ),
        );

        // ---- Addon B: overlapping IMDb id (search dedup) + own item ----
        self.set_route(
            "/b/manifest.json",
            FixtureResponse::json(
                r#"{"id":"org.example.dev-fixture-b","version":"0.2.0",
                    "name":"Dev Fixture Addon B (test only)",
                    "resources":["catalog","meta"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"search","name":"Fixture B Search",
                      "extra":[{"name":"search","isRequired":true}]}]}"#,
            ),
        );
        self.set_route(
            "/b/catalog/movie/search/search=fixture.json",
            FixtureResponse::json(
                r#"{"metas":[
                  {"id":"tt0000001","type":"movie","name":"Fixture Film One (B copy)"},
                  {"id":"tt0000007","type":"movie","name":"Fixture Film Seven"}
                ]}"#,
            ),
        );

        // ---- Broken addon: valid manifest, catalog 500s ----
        self.set_route(
            "/broken/manifest.json",
            FixtureResponse::json(
                r#"{"id":"org.example.dev-fixture-broken","version":"0.1.0",
                    "name":"Dev Fixture Broken Addon (test only)",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{"type":"movie","id":"top","name":"Broken Top",
                      "extra":[{"name":"search"}]}]}"#,
            ),
        );
        self.set_route(
            "/broken/catalog/movie/top.json",
            FixtureResponse::status(500),
        );
        self.set_route(
            "/broken/catalog/movie/top/search=fixture.json",
            FixtureResponse::status(500),
        );

        // ---- Bad manifests ----
        self.set_route(
            "/badmanifest/manifest.json",
            FixtureResponse::json(
                r#"{"id":"","version":"1.0.0","name":"Bad","resources":["catalog"],"types":["movie"]}"#,
            ),
        );
        self.set_route(
            "/notjson/manifest.json",
            FixtureResponse::json("this is not json"),
        );

        // ---- Images (magic bytes only; not real pictures) ----
        self.set_route(
            "/img/poster.jpg",
            FixtureResponse::bytes("image/jpeg", jpeg_bytes(2048)),
        );
        self.set_route(
            "/img/backdrop.png",
            FixtureResponse::bytes("image/png; charset=binary", png_bytes(1024)),
        );
        self.set_route(
            "/img/anim.gif",
            FixtureResponse::bytes("image/gif", b"GIF89a-fixture".to_vec()),
        );
        self.set_route(
            "/img/fake.jpg",
            FixtureResponse::bytes("image/jpeg", b"definitely not a jpeg".to_vec()),
        );
        self.set_route(
            "/img/big.jpg",
            FixtureResponse::bytes("image/jpeg", jpeg_bytes(64 * 1024)),
        );
    }
}

pub fn manifest_a(version: &str) -> String {
    format!(
        r#"{{"id":"org.example.dev-fixture-a","version":"{version}",
            "name":"Dev Fixture Addon A (test only)",
            "description":"Invented fixture data for local tests; not a real provider.",
            "resources":["catalog",
              {{"name":"meta","types":["movie","series"],"idPrefixes":["tt","fixture:"]}}],
            "types":["movie","series"],"idPrefixes":["tt","fixture:"],
            "catalogs":[
              {{"type":"movie","id":"top","name":"Fixture Top Movies",
                "extra":[{{"name":"genre","options":["Drama","Comedy"]}},{{"name":"skip"}}]}},
              {{"type":"movie","id":"search","name":"Fixture Movie Search",
                "extra":[{{"name":"search","isRequired":true}}]}},
              {{"type":"series","id":"top","name":"Fixture Top Series","extra":[{{"name":"skip"}}]}},
              {{"type":"series","id":"search","name":"Fixture Series Search",
                "extra":[{{"name":"search","isRequired":true}}]}}
            ]}}"#
    )
}

pub fn jpeg_bytes(len: usize) -> Vec<u8> {
    let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0];
    v.resize(len.max(4), 0xAB);
    v
}

pub fn png_bytes(len: usize) -> Vec<u8> {
    // Structurally complete fake PNG declaring 500x750 (filler in
    // the IHDR dimension fields would declare a dimension bomb).
    let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    v.extend_from_slice(&[0, 0, 0, 13]);
    v.extend_from_slice(b"IHDR");
    v.extend_from_slice(&500u32.to_be_bytes());
    v.extend_from_slice(&750u32.to_be_bytes());
    v.resize(len.max(45) - 12, 0xCD);
    v.extend_from_slice(&[
        0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
    ]);
    v
}
