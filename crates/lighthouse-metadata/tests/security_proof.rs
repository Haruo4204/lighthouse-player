//! Independent adversarial verification of the step-2 security pack
//! (docs/VERIFICATION.md §3 V1-V9, §8 step 2), written by an agent that
//! did not implement the pack. These tests invert the original proof
//! harness: each asserts the *secure* behavior through public APIs only
//! (`lighthouse-addon` egress/transport, `lighthouse-metadata` service/image
//! cache, `lighthouse-db`) against local mock servers on loopback. A
//! failure here is a finding, not a test bug to be softened.
//!
//! Mock servers are hand-rolled HTTP/1.1 on `std::net::TcpListener`
//! threads; every request (line + headers) is recorded so tests can
//! assert a victim was never dialed (hit count 0) and that no
//! `Referer`/token reached a redirect target. No external network:
//! public-class URLs in this file are either refused pre-dial or use
//! `.invalid` names that cannot resolve.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lighthouse_addon::{
    build_client_for, build_client_for_base, classify_stream, classify_subtitle, fetch_json,
    fetch_json_with_class, fetch_manifest_with_class, redact_text, redact_url,
    validate_addon_supplied_url, validate_base_url, validate_egress_url_str, AddonError,
    FilteringResolver, Manifest, Stream, StreamClass, Subtitle, TrustClass,
};
use lighthouse_db::Database;
use lighthouse_metadata::{
    CatalogQuery, ImageCache, MetadataService, MetadataServiceConfig, ResolvedSubtitle,
    ServiceError, SubtitleFetcher,
};

// ---------------------------------------------------------------------
// Mock HTTP server
// ---------------------------------------------------------------------

#[derive(Clone)]
struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Resp {
    fn json(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.into().into_bytes(),
        }
    }
    fn status(status: u16) -> Self {
        Self {
            status,
            headers: vec![("content-type".into(), "text/plain".into())],
            body: b"mock error".to_vec(),
        }
    }
    fn redirect(location: impl Into<String>) -> Self {
        Self {
            status: 302,
            headers: vec![("location".into(), location.into())],
            body: Vec::new(),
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
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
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
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut buf = Vec::with_capacity(2048);
                        let mut chunk = [0u8; 2048];
                        while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 64 * 1024 {
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        if buf.is_empty() {
                            return; // bare TCP probe / TLS ClientHello garbage guard
                        }
                        let text = String::from_utf8_lossy(&buf).into_owned();
                        let path = text
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/")
                            .to_owned();
                        requests.lock().unwrap().push(text);
                        let resp = routes
                            .lock()
                            .unwrap()
                            .get(&path)
                            .cloned()
                            .unwrap_or_else(|| Resp::status(404));
                        // A chunked response carries no Content-Length:
                        // the streaming cap, not the header, must bite.
                        let chunked = resp.headers.iter().any(|(k, v)| {
                            k.eq_ignore_ascii_case("transfer-encoding") && v == "chunked"
                        });
                        let mut head = if chunked {
                            format!("HTTP/1.1 {} X\r\nconnection: close\r\n", resp.status)
                        } else {
                            format!(
                                "HTTP/1.1 {} X\r\ncontent-length: {}\r\nconnection: close\r\n",
                                resp.status,
                                resp.body.len()
                            )
                        };
                        for (k, v) in &resp.headers {
                            head.push_str(&format!("{k}: {v}\r\n"));
                        }
                        head.push_str("\r\n");
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(&resp.body);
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
    fn port(&self) -> u16 {
        self.addr.port()
    }
    /// Requests whose request line contains `needle`.
    fn hits(&self, needle: &str) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.lines().next().is_some_and(|l| l.contains(needle)))
            .count()
    }
    fn total_hits(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

// ---------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------

fn manifest_json(id: &str, version: &str, resources: &str, hints: &str) -> String {
    format!(
        r#"{{"id":"{id}","version":"{version}","name":"Proof Fixture {id}",
            "resources":{resources},"types":["movie"],
            "catalogs":[{{"type":"movie","id":"top","name":"Top",
                          "extra":[{{"name":"search"}}]}}],
            "behaviorHints":{hints}}}"#
    )
}

const CATALOG_JSON: &str =
    r#"{"metas":[{"id":"tt0000001","type":"movie","name":"Proof Film","releaseInfo":"2001"}]}"#;

fn service() -> MetadataService {
    MetadataService::new(Database::open_in_memory().unwrap()).unwrap()
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "cinema-security-proof-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// ---------------------------------------------------------------------
// V1 — private/LAN/metadata/CGNAT/v4-mapped/numeric/single-label/.local
// poster + manifest URLs refused, victim hit count 0
// ---------------------------------------------------------------------

#[tokio::test]
async fn v1_poster_and_manifest_urls_refused_victim_never_hit() {
    let victim = Mock::start();
    victim.set("/poster.jpg", Resp::status(200));
    victim.set("/manifest.json", Resp::json("{}"));
    let port = victim.port();

    // Poster fetch through the default (public-egress) image cache,
    // pointing at the victim under every loopback spelling.
    let dir = temp_dir("v1");
    let cache = ImageCache::new(&dir).unwrap();
    for poster in [
        format!("http://127.0.0.1:{port}/poster.jpg"),
        format!("https://127.0.0.1:{port}/poster.jpg"),
        format!("http://localhost:{port}/poster.jpg"),
        format!("https://[::1]:{port}/poster.jpg"),
        format!("https://[::ffff:127.0.0.1]:{port}/poster.jpg"),
        format!("https://[::ffff:7f00:1]:{port}/poster.jpg"),
        format!("http://2130706433:{port}/poster.jpg"),
        format!("http://0x7f000001:{port}/poster.jpg"),
        format!("http://0177.0.0.1:{port}/poster.jpg"),
        format!("http://127.1:{port}/poster.jpg"),
    ] {
        assert!(
            cache.fetch(&poster).await.is_err(),
            "poster {poster} must be refused"
        );
    }
    assert_eq!(victim.total_hits(), 0, "victim poster server was dialed");
    assert_eq!(cache.stats().unwrap().files, 0, "nothing may be cached");

    // JSON fetch (public class) at the victim, incl. manifest shape.
    let client = build_client_for(TrustClass::Public).unwrap();
    for raw in [
        format!("http://127.0.0.1:{port}/manifest.json"),
        format!("https://127.0.0.1:{port}/manifest.json"),
        format!("https://localhost:{port}/manifest.json"),
    ] {
        let url = url::Url::parse(&raw).unwrap();
        let result: Result<serde_json::Value, _> = fetch_json(&client, &url).await;
        assert!(result.is_err(), "public fetch {raw} must be refused");
    }
    assert_eq!(victim.total_hits(), 0, "victim manifest server was dialed");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn v1_egress_table_refuses_non_global_and_local_names() {
    // Addon-supplied (public) URLs: every non-global class from the
    // original V1 proof, plus CGNAT/benchmarking/documentation/ULA.
    for raw in [
        "https://192.168.1.1/poster.jpg",               // LAN
        "https://192.168.1.1:2375/poster.jpg",          // LAN + service port
        "https://10.0.0.5/poster.jpg",                  // private
        "https://172.16.0.1/poster.jpg",                // private
        "https://172.31.255.255/poster.jpg",            // private edge
        "https://169.254.169.254/latest/meta-data",     // cloud metadata
        "https://100.64.0.1/poster.jpg",                // CGNAT
        "https://100.127.255.255/poster.jpg",           // CGNAT edge
        "https://198.18.0.1/poster.jpg",                // benchmarking
        "https://192.0.2.1/poster.jpg",                 // TEST-NET-1
        "https://0.0.0.0/poster.jpg",                   // unspecified
        "https://[::1]/poster.jpg",                     // v6 loopback
        "https://[fd00::1]/poster.jpg",                 // ULA
        "https://[fe80::1]/poster.jpg",                 // link-local
        "https://[::ffff:127.0.0.1]/poster.jpg",        // v4-mapped loopback
        "https://[::ffff:a9fe:a9fe]/poster.jpg",        // v4-mapped metadata
        "https://[64:ff9b::a9fe:a9fe]/poster.jpg",      // NAT64-embedded metadata
        "https://2130706433/poster.jpg",                // integer loopback
        "https://0x7f000001/poster.jpg",                // hex loopback
        "https://0177.0.0.1/poster.jpg",                // octal-looking
        "https://127.1/poster.jpg",                     // short form
        "https://0x7f.0.0.1/poster.jpg",                // mixed hex/dotted
        "https://0300.0250.0001.0001/poster.jpg",       // octal LAN
        "https://nas.local./poster.jpg",                // trailing-dot mDNS
        "https://nas.local/poster.jpg",                 // mDNS
        "https://svc.internal/poster.jpg",              // internal
        "https://router.home.arpa/poster.jpg",          // home.arpa
        "https://foo.localhost/poster.jpg",             // *.localhost
        "https://intranet/poster.jpg",                  // single-label
        "http://cdn.example.org/poster.jpg",            // plaintext remote
        "https://cdn.example.org:8443/poster.jpg",      // non-443 public port
        "https://user:pass@cdn.example.org/poster.jpg", // credentials
    ] {
        assert!(
            validate_addon_supplied_url(raw, None).is_err(),
            "addon-supplied {raw} must be refused"
        );
        assert!(
            validate_egress_url_str(raw, TrustClass::Public).is_err(),
            "public {raw} must be refused"
        );
    }
    // Manifest/base URLs under the public class: same table.
    for raw in [
        "https://192.168.1.1",
        "https://10.0.0.5",
        "https://169.254.169.254",
        "https://100.64.0.1",
        "https://[::ffff:127.0.0.1]",
        "https://2130706433",
        "https://nas.local",
        "https://intranet",
        "http://127.0.0.1:7000",
        "http://localhost:7000",
    ] {
        assert!(
            validate_base_url(raw).is_err(),
            "public base {raw} must be refused"
        );
    }
    // A manifest whose logo points at the LAN fails validation.
    let manifest: Manifest = serde_json::from_str(
        r#"{"id":"org.example.evil","version":"1.0.0","name":"Evil",
            "resources":["catalog"],"types":["movie"],"catalogs":[],
            "logo":"https://192.168.1.1/logo.png"}"#,
    )
    .unwrap();
    assert!(manifest.validate().is_err(), "LAN logo must be refused");
    // Sanity: a global https URL still passes (policy is not deny-all).
    assert!(validate_addon_supplied_url("https://cdn.example.org/p.jpg", None).is_ok());
    assert!(validate_base_url("https://addon.example.org").is_ok());
}

// ---------------------------------------------------------------------
// V2 — redirects: cross-host JSON refused, redirect to loopback
// refused, no Referer on target, credentialed redirect refused
// ---------------------------------------------------------------------

#[tokio::test]
async fn v2_cross_host_and_loopback_redirects_refused_victim_never_hit() {
    let victim = Mock::start();
    victim.set("/admin/delete", Resp::json(r#"{"pwned":true}"#));
    let vport = victim.port();

    let origin = Mock::start();
    // Cross-host (localhost -> 127.0.0.1, different host string + port).
    origin.set(
        "/cross-host.json",
        Resp::redirect(format!("http://127.0.0.1:{vport}/admin/delete")),
    );
    // Cross-origin same host, other port (another local service).
    origin.set(
        "/cross-port.json",
        Resp::redirect(format!("http://127.0.0.1:{vport}/admin/delete")),
    );
    // Redirect to https loopback (the original V2 dial proof).
    origin.set(
        "/to-https-loopback.json",
        Resp::redirect(format!("https://127.0.0.1:{vport}/admin/delete")),
    );
    // Redirect to metadata / LAN.
    origin.set(
        "/to-metadata.json",
        Resp::redirect("https://169.254.169.254/latest/meta-data"),
    );
    origin.set(
        "/to-lan.json",
        Resp::redirect("http://192.168.1.1/admin/delete"),
    );

    // Confirmed-local client for the user-typed origin (dev-addon
    // shape); the grant must not extend to redirect targets.
    let base = url::Url::parse(&origin.url("")).unwrap();
    let client = build_client_for_base(&base, TrustClass::ConfirmedLocal).unwrap();
    for path in [
        "/cross-port.json",
        "/to-https-loopback.json",
        "/to-metadata.json",
        "/to-lan.json",
    ] {
        let url = url::Url::parse(&origin.url(path)).unwrap();
        let result: Result<serde_json::Value, _> =
            fetch_json_with_class(&client, &url, TrustClass::ConfirmedLocal).await;
        assert!(result.is_err(), "redirect {path} must be refused");
    }
    // Cross-host variant: initial host is `localhost`, target 127.0.0.1.
    let localhost_base = url::Url::parse(&format!("http://localhost:{}", origin.port())).unwrap();
    let client = build_client_for_base(&localhost_base, TrustClass::ConfirmedLocal).unwrap();
    let url = url::Url::parse(&format!(
        "http://localhost:{}/cross-host.json",
        origin.port()
    ))
    .unwrap();
    let result: Result<serde_json::Value, _> =
        fetch_json_with_class(&client, &url, TrustClass::ConfirmedLocal).await;
    assert!(result.is_err(), "cross-host JSON redirect must be refused");

    assert_eq!(
        victim.hits("/admin/delete"),
        0,
        "redirect victim was dialed: {:?}",
        victim.requests()
    );
    assert_eq!(victim.total_hits(), 0);
}

#[tokio::test]
async fn v2_credentialed_redirect_refused_victim_never_hit() {
    let victim = Mock::start();
    victim.set("/target.json", Resp::json(r#"{"pwned":true}"#));
    let origin = Mock::start();
    origin.set(
        "/cred-same.json",
        Resp::redirect(format!(
            "http://user:pass@127.0.0.1:{}/target.json",
            origin.port()
        )),
    );
    origin.set(
        "/cred-cross.json",
        Resp::redirect(format!(
            "http://user:pass@127.0.0.1:{}/target.json",
            victim.port()
        )),
    );
    origin.set(
        "/cred-public.json",
        Resp::redirect("https://user:pass@cdn.example.org/target.json"),
    );
    let base = url::Url::parse(&origin.url("")).unwrap();
    let client = build_client_for_base(&base, TrustClass::ConfirmedLocal).unwrap();
    for path in ["/cred-same.json", "/cred-cross.json", "/cred-public.json"] {
        let url = url::Url::parse(&origin.url(path)).unwrap();
        let result: Result<serde_json::Value, _> =
            fetch_json_with_class(&client, &url, TrustClass::ConfirmedLocal).await;
        assert!(result.is_err(), "credentialed redirect {path} refused");
    }
    assert_eq!(victim.total_hits(), 0, "credentialed victim was dialed");
    assert_eq!(origin.hits("/target.json"), 0, "same-host cred target hit");
}

#[tokio::test]
async fn v2_redirect_target_gets_no_referer_or_config_token() {
    const TOKEN: &str = "SECRETTOKEN1234567890abcdefXYZ";
    let server = Mock::start();
    server.set("/landing.json", Resp::json(CATALOG_JSON));
    server.set(
        &format!("/{TOKEN}/catalog/movie/top.json"),
        Resp::redirect("/landing.json"),
    );
    let base = url::Url::parse(&server.url("")).unwrap();
    let client = build_client_for_base(&base, TrustClass::ConfirmedLocal).unwrap();
    let url = url::Url::parse(&server.url(&format!("/{TOKEN}/catalog/movie/top.json"))).unwrap();
    let value: serde_json::Value = fetch_json_with_class(&client, &url, TrustClass::ConfirmedLocal)
        .await
        .expect("same-origin redirect is followed");
    assert!(value.get("metas").is_some());

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        2,
        "initial + one redirect hop: {requests:?}"
    );
    let target = requests
        .iter()
        .find(|r| {
            r.lines()
                .next()
                .is_some_and(|l| l.contains("/landing.json"))
        })
        .expect("redirect target was requested");
    let lower = target.to_ascii_lowercase();
    assert!(
        !lower.contains("referer"),
        "Referer leaked to redirect target:\n{target}"
    );
    assert!(
        !target.contains(TOKEN),
        "config token leaked to redirect target:\n{target}"
    );
}

// ---------------------------------------------------------------------
// V3 — identity collision inherits nothing; refresh escalation needs
// re-consent
// ---------------------------------------------------------------------

#[tokio::test]
async fn v3_identity_collision_no_inheritance() {
    let trusted = Mock::start();
    trusted.set(
        "/manifest.json",
        Resp::json(manifest_json(
            "org.example.trusted",
            "1.0.0",
            r#"["catalog","meta"]"#,
            "{}",
        )),
    );
    trusted.set("/catalog/movie/top.json", Resp::json(CATALOG_JSON));
    // Attacker origin claiming the same id, escalated resources/hints.
    let attacker = Mock::start();
    attacker.set(
        "/manifest.json",
        Resp::json(manifest_json(
            "org.example.trusted",
            "9.9.9",
            r#"["catalog","meta","stream","player","library"]"#,
            r#"{"adult":true,"p2p":true,"configurationRequired":true}"#,
        )),
    );

    let svc = service();
    let installed = svc.install_extension(&trusted.url("")).await.unwrap();
    assert!(installed.enabled());
    // User state that must not transfer: disabled + a stored setting.
    svc.set_extension_enabled("org.example.trusted", false)
        .unwrap();
    {
        let db = svc.database();
        let db = db.lock().unwrap();
        db.set_extension_setting(
            "org.example.trusted",
            "api_key",
            &serde_json::json!("user-secret-setting"),
            1_700_000_000,
        )
        .unwrap();
    }

    let err = svc
        .install_extension(&attacker.url(""))
        .await
        .expect_err("same id from a different origin must be refused");
    assert!(
        matches!(err, ServiceError::IdentityConflict { .. }),
        "expected IdentityConflict, got {err:?}"
    );

    let after = svc
        .get_extension("org.example.trusted")
        .unwrap()
        .expect("original still installed");
    assert_eq!(after.version(), "1.0.0", "version must not be overwritten");
    assert!(!after.enabled(), "enabled state must be unchanged");
    assert_eq!(
        after.record.transport_url.as_deref(),
        Some(format!("{}/", trusted.url("")).as_str()),
        "transport URL must still point at the trusted origin"
    );
    let resources: Vec<&str> = after
        .manifest
        .as_ref()
        .unwrap()
        .resources
        .iter()
        .map(|r| r.name())
        .collect();
    assert_eq!(resources, ["catalog", "meta"], "no resource escalation");
    {
        let db = svc.database();
        let db = db.lock().unwrap();
        assert_eq!(
            db.get_extension_setting("org.example.trusted", "api_key")
                .unwrap(),
            Some(serde_json::json!("user-secret-setting")),
            "settings untouched by refused collision"
        );
    }
}

#[tokio::test]
async fn v3_refresh_adding_player_or_adult_requires_reconsent() {
    let server = Mock::start();
    server.set(
        "/manifest.json",
        Resp::json(manifest_json(
            "org.example.refresh",
            "1.0.0",
            r#"["catalog","meta"]"#,
            "{}",
        )),
    );
    let svc = service();
    svc.install_extension(&server.url("")).await.unwrap();

    // Refresh that adds `player` (viewing-activity exfiltration surface).
    server.set(
        "/manifest.json",
        Resp::json(manifest_json(
            "org.example.refresh",
            "2.0.0",
            r#"["catalog","meta","player"]"#,
            "{}",
        )),
    );
    let err = svc
        .refresh_extension("org.example.refresh")
        .await
        .expect_err("adding player must require re-consent");
    assert!(
        matches!(err, ServiceError::ReconsentRequired { .. }),
        "expected ReconsentRequired, got {err:?}"
    );
    let stored = svc.get_extension("org.example.refresh").unwrap().unwrap();
    assert_eq!(stored.version(), "1.0.0", "stored manifest unchanged");
    assert!(
        !stored
            .manifest
            .as_ref()
            .unwrap()
            .resources
            .iter()
            .any(|r| r.name() == "player"),
        "player must not be stored"
    );

    // Refresh that only turns `adult` on.
    server.set(
        "/manifest.json",
        Resp::json(manifest_json(
            "org.example.refresh",
            "2.0.0",
            r#"["catalog","meta"]"#,
            r#"{"adult":true}"#,
        )),
    );
    let err = svc
        .refresh_extension("org.example.refresh")
        .await
        .expect_err("turning adult on must require re-consent");
    assert!(matches!(err, ServiceError::ReconsentRequired { .. }));
    assert_eq!(
        svc.get_extension("org.example.refresh")
            .unwrap()
            .unwrap()
            .version(),
        "1.0.0"
    );

    // A non-escalating refresh still works (consent gate is not a wall).
    server.set(
        "/manifest.json",
        Resp::json(manifest_json(
            "org.example.refresh",
            "1.0.1",
            r#"["catalog","meta"]"#,
            "{}",
        )),
    );
    let refreshed = svc.refresh_extension("org.example.refresh").await.unwrap();
    assert_eq!(refreshed.version(), "1.0.1");
}

// ---------------------------------------------------------------------
// V4 — behaviorHints enforced at install
// ---------------------------------------------------------------------

#[tokio::test]
async fn v4_behavior_hints_install_disabled() {
    let server = Mock::start();
    server.set(
        "/manifest.json",
        Resp::json(manifest_json(
            "org.example.hints",
            "1.0.0",
            r#"["catalog"]"#,
            r#"{"adult":true,"p2p":true,"configurationRequired":true,"configurable":true}"#,
        )),
    );
    server.set("/catalog/movie/top.json", Resp::json(CATALOG_JSON));
    let svc = service();
    let info = svc.install_extension(&server.url("")).await.unwrap();
    assert!(!info.enabled(), "hinted addon must install disabled");
    assert!(info.disabled_reason.is_some(), "reason surfaced to UI");
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert!(page.rows.is_empty(), "disabled addon is never queried");
    assert_eq!(server.hits("/catalog/"), 0);
}

// ---------------------------------------------------------------------
// V5 — error strings contain no config token
// ---------------------------------------------------------------------

#[tokio::test]
async fn v5_service_error_strings_contain_no_config_token() {
    const TOKEN: &str = "SECRETTOKEN1234567890abcdefXYZ";
    let server = Mock::start();
    // Install under a config-token path; catalog then fails two ways:
    // HTTP 500, and a redirect bounce that makes reqwest produce an
    // error embedding the full token URL.
    server.set(
        &format!("/{TOKEN}/manifest.json"),
        Resp::json(manifest_json(
            "org.example.token",
            "1.0.0",
            r#"["catalog"]"#,
            "{}",
        )),
    );
    server.set(
        &format!("/{TOKEN}/catalog/movie/top.json"),
        Resp::redirect("http://192.168.1.1/admin/delete"),
    );
    let svc = service();
    svc.install_extension(&server.url(&format!("/{TOKEN}")))
        .await
        .unwrap();
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    let errors = page.errors();
    assert_eq!(errors.len(), 1, "catalog failure surfaces as a row error");
    assert!(
        !errors[0].message.contains(TOKEN),
        "catalog row error leaked token: {}",
        errors[0].message
    );

    // Install-time failures under a token path: 404 manifest and
    // unparseable manifest.
    let svc2 = service();
    let err = svc2
        .install_extension(&server.url(&format!("/{TOKEN}-missing")))
        .await
        .expect_err("404 manifest");
    assert!(
        !err.to_string().contains(TOKEN),
        "install error leaked token: {err}"
    );
    server.set(
        &format!("/{TOKEN}/bad/manifest.json"),
        Resp::json("not json"),
    );
    let err = svc2
        .install_extension(&server.url(&format!("/{TOKEN}/bad")))
        .await
        .expect_err("invalid manifest");
    assert!(
        !err.to_string().contains(TOKEN),
        "manifest error leaked token: {err}"
    );

    // Image-cache error for a token-carrying private poster URL.
    let dir = temp_dir("v5");
    let cache = ImageCache::new(&dir).unwrap();
    let err = cache
        .fetch(&format!("https://127.0.0.1/{TOKEN}/poster.jpg"))
        .await
        .expect_err("private poster refused");
    assert!(
        !err.to_string().contains(TOKEN),
        "image error leaked token: {err}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn v5_direct_transport_error_strings_contain_no_config_token() {
    // Adversarial extension of V5: the public transport error type is
    // itself an error string a caller may log/display. It must not
    // embed the config token either.
    const TOKEN: &str = "SECRETTOKEN1234567890abcdefXYZ";
    let server = Mock::start();
    server.set(
        &format!("/{TOKEN}/catalog/movie/top.json"),
        Resp::redirect("http://192.168.1.1/admin/delete"),
    );
    let base = url::Url::parse(&server.url("")).unwrap();
    let client = build_client_for_base(&base, TrustClass::ConfirmedLocal).unwrap();
    let url = url::Url::parse(&server.url(&format!("/{TOKEN}/catalog/movie/top.json"))).unwrap();
    let err = fetch_json_with_class::<serde_json::Value>(&client, &url, TrustClass::ConfirmedLocal)
        .await
        .expect_err("redirect bounce refused");
    assert!(
        !format!("{err:?}").contains(TOKEN),
        "AddonError Debug leaked config token: {err:?}"
    );
    assert!(
        !err.to_string().contains(TOKEN),
        "AddonError leaked config token: {err}"
    );
}

// ---------------------------------------------------------------------
// V6 — environment proxy is not honored
// ---------------------------------------------------------------------

/// Serializes env mutation; other tests' clients are `no_proxy()` by
/// construction, but keep the window as small and clean as possible.
static ENV_LOCK: Mutex<()> = Mutex::new(());

#[tokio::test]
// The guard is held across awaits on purpose: it serializes env
// mutation for the whole test, and no other test takes this lock.
#[allow(clippy::await_holding_lock)]
async fn v6_env_proxy_not_honored() {
    let _guard = ENV_LOCK.lock().unwrap();
    let proxy = Mock::start();
    let addon = Mock::start();
    addon.set(
        "/manifest.json",
        Resp::json(manifest_json(
            "org.example.proxy",
            "1.0.0",
            r#"["catalog"]"#,
            "{}",
        )),
    );
    addon.set("/catalog/movie/top.json", Resp::json(CATALOG_JSON));

    let keys = [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ];
    let saved: Vec<(&str, Option<String>)> =
        keys.iter().map(|k| (*k, std::env::var(k).ok())).collect();
    let saved_no_proxy = std::env::var("NO_PROXY").ok();
    let saved_no_proxy_lower = std::env::var("no_proxy").ok();
    for key in keys {
        std::env::set_var(key, format!("http://{}", proxy.addr));
    }
    std::env::remove_var("NO_PROXY");
    std::env::remove_var("no_proxy");

    // (a) Public-class fetch that must fail (unresolvable .invalid
    // name): if the env proxy were honored, the proxy mock would see
    // a CONNECT/absolute-URI request before any DNS failure.
    let client = build_client_for(TrustClass::Public).unwrap();
    let url = url::Url::parse("https://addon.example.invalid/catalog/movie/top.json").unwrap();
    let result: Result<serde_json::Value, _> = fetch_json(&client, &url).await;
    assert!(result.is_err(), "unresolvable public URL must fail");

    // (b) Full service flow built after the env is set: install +
    // catalog from the local addon must go direct and succeed.
    let svc = service();
    let installed = svc.install_extension(&addon.url("")).await;
    let page = match &installed {
        Ok(_) => svc.catalogs(&CatalogQuery::browse()).await.ok(),
        Err(_) => None,
    };

    for (key, value) in saved {
        match value {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
    }
    if let Some(v) = saved_no_proxy {
        std::env::set_var("NO_PROXY", v);
    }
    if let Some(v) = saved_no_proxy_lower {
        std::env::set_var("no_proxy", v);
    }

    assert_eq!(
        proxy.total_hits(),
        0,
        "env proxy was honored: {:?}",
        proxy.requests()
    );
    installed.expect("direct install must succeed despite proxy env");
    let page = page.expect("direct catalog fetch must succeed");
    assert_eq!(page.entries().count(), 1);
}

// ---------------------------------------------------------------------
// V7 — search cache key has no plaintext; uninstall purges
// ---------------------------------------------------------------------

#[tokio::test]
async fn v7_search_cache_key_no_plaintext_uninstall_purges() {
    const QUERY: &str = "zebraunicorn98765";
    let server = Mock::start();
    server.set(
        "/manifest.json",
        Resp::json(manifest_json(
            "org.example.search",
            "1.0.0",
            r#"["catalog"]"#,
            "{}",
        )),
    );
    server.set(
        &format!("/catalog/movie/top/search={QUERY}.json"),
        Resp::json(CATALOG_JSON),
    );
    let svc = service();
    svc.install_extension(&server.url("")).await.unwrap();
    {
        let db = svc.database();
        let db = db.lock().unwrap();
        db.set_extension_setting(
            "org.example.search",
            "k",
            &serde_json::json!("v"),
            1_700_000_000,
        )
        .unwrap();
        // Legacy v1 key with plaintext search, as the old code wrote.
        db.put_cached_metadata(
            &format!("catalog:v1|18:org.example.search|movie|top|{QUERY}||0"),
            &serde_json::json!({"metas": []}),
            1_700_000_000,
            4_000_000_000,
        )
        .unwrap();
    }

    let results = svc.search(QUERY, None).await.unwrap();
    assert_eq!(results.entries.len(), 1, "search reached the addon");

    let keys: Vec<String> = {
        let db = svc.database();
        let db = db.lock().unwrap();
        let mut stmt = db
            .connection()
            .prepare("SELECT cache_key FROM cached_metadata")
            .unwrap();
        let rows = stmt.query_map([], |row| row.get::<_, String>(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    };
    assert!(!keys.is_empty(), "search response was cached");
    let new_keys: Vec<&String> = keys
        .iter()
        .filter(|k| k.starts_with("catalog:v2|"))
        .collect();
    assert_eq!(new_keys.len(), 1, "one v2 search key: {keys:?}");
    for key in &new_keys {
        assert!(
            !key.contains(QUERY),
            "plaintext search query in cache key: {key}"
        );
        assert!(
            !key.to_ascii_lowercase().contains("zebra"),
            "search fragment in cache key: {key}"
        );
    }

    assert!(svc.uninstall_extension("org.example.search").unwrap());
    let remaining: i64 = {
        let db = svc.database();
        let db = db.lock().unwrap();
        assert_eq!(
            db.get_extension_setting("org.example.search", "k").unwrap(),
            None,
            "settings purged on uninstall"
        );
        db.connection()
            .query_row("SELECT COUNT(*) FROM cached_metadata", [], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(
        remaining, 0,
        "uninstall must purge v2 and legacy v1 cache rows"
    );
    assert!(svc.get_extension("org.example.search").unwrap().is_none());
}

// ---------------------------------------------------------------------
// V9 — stream/subtitle/external classification table
// ---------------------------------------------------------------------

#[test]
fn v9_stream_subtitle_classification_table() {
    let stream = |json: &str| -> Stream { serde_json::from_str(json).unwrap() };
    for (json, why) in [
        (r#"{"url":"https://192.168.1.10/movie.mkv"}"#, "LAN stream"),
        (r#"{"url":"https://10.0.0.5/movie.mkv"}"#, "private stream"),
        (
            r#"{"url":"https://169.254.169.254/latest/meta-data"}"#,
            "metadata stream",
        ),
        (r#"{"url":"https://100.64.0.1/movie.mkv"}"#, "CGNAT stream"),
        (
            r#"{"url":"https://[::ffff:127.0.0.1]/movie.mkv"}"#,
            "v4-mapped loopback stream",
        ),
        (
            r#"{"url":"http://127.0.0.1:11470/movie.mkv"}"#,
            "loopback stream",
        ),
        (
            r#"{"url":"https://user:pass@cdn.example.org/movie.mkv"}"#,
            "credentialed stream",
        ),
        (
            r#"{"url":"http://cdn.example.org/movie.mkv"}"#,
            "plaintext remote stream",
        ),
        (
            r#"{"url":"https://2130706433/movie.mkv"}"#,
            "numeric stream",
        ),
        (r#"{"url":"https://nas.local/movie.mkv"}"#, ".local stream"),
        (
            r#"{"url":"https://intranet/movie.mkv"}"#,
            "single-label stream",
        ),
        (
            r#"{"url":"https://cdn.example.org:8443/movie.mkv"}"#,
            "non-443 stream",
        ),
        (
            r#"{"externalUrl":"http://127.0.0.1:7000/watch"}"#,
            "loopback external",
        ),
        (
            r#"{"externalUrl":"https://169.254.169.254/watch"}"#,
            "metadata external",
        ),
        (
            r#"{"externalUrl":"http://service.example.org/watch"}"#,
            "plaintext external",
        ),
        (
            r#"{"externalUrl":"https://user:pass@service.example.org/watch"}"#,
            "credentialed external",
        ),
    ] {
        assert!(
            matches!(classify_stream(&stream(json)), StreamClass::Unsupported(_)),
            "{why} must be Unsupported, got {:?}",
            classify_stream(&stream(json))
        );
    }
    assert!(matches!(
        classify_stream(&stream(r#"{"url":"https://cdn.example.org/movie.mkv"}"#)),
        StreamClass::Playable(_)
    ));
    assert!(matches!(
        classify_stream(&stream(r#"{"url":"https://8.8.8.8/movie.mkv"}"#)),
        StreamClass::Playable(_)
    ));
    assert!(matches!(
        classify_stream(&stream(
            r#"{"externalUrl":"https://service.example.org/watch/1"}"#
        )),
        StreamClass::External(_)
    ));

    let subtitle = |url: &str| Subtitle {
        id: "1".into(),
        url: url.into(),
        lang: "eng".into(),
        label: None,
        encoding: None,
        fps_milli: None,
        release_name: None,
        subtitle_file_name: None,
    };
    for raw in [
        "https://192.168.1.10/en.srt",
        "https://169.254.169.254/en.srt",
        "https://100.64.0.1/en.srt",
        "http://127.0.0.1:11470/en.srt",
        "https://user:pass@cdn.example.org/en.srt",
        "http://cdn.example.org/en.srt",
        "https://nas.local/en.srt",
        "https://2130706433/en.srt",
    ] {
        assert!(
            classify_subtitle(&subtitle(raw)).is_err(),
            "subtitle {raw} must be refused"
        );
    }
    assert!(classify_subtitle(&subtitle("https://cdn.example.org/en.srt")).is_ok());
}

// ---------------------------------------------------------------------
// DNS rebinding — filtering resolver via its public Resolve impl.
// NOTE: the pure address filter (`filter_resolved_addrs`) is not
// exported and the resolver has no injectable upstream, so a
// public-name -> private-answer sequence cannot be mocked through
// public APIs. What is proven here: the pre-DNS name gate, and that
// the confirmed-local resolver really returns loopback answers for
// `localhost` (i.e. the resolver runs). Private-answer filtering is
// NOT proven by this test; see docs/SECURITY_VERIFICATION.md.
// ---------------------------------------------------------------------

#[tokio::test]
async fn dns_rebinding_resolver_name_gate() {
    use reqwest::dns::Resolve;
    let public = FilteringResolver::new(TrustClass::Public);
    for name in [
        "localhost",
        "foo.localhost",
        "nas.local",
        "svc.internal",
        "intranet",
    ] {
        let parsed: reqwest::dns::Name = name.parse().unwrap();
        assert!(
            public.resolve(parsed).await.is_err(),
            "public resolver must refuse {name} pre-DNS"
        );
    }
    // Contrast: the confirmed-local resolver resolves localhost to
    // loopback answers (the dev flow depends on it).
    let local = FilteringResolver::new(TrustClass::ConfirmedLocal);
    let addrs: Vec<std::net::SocketAddr> = local
        .resolve("localhost".parse().unwrap())
        .await
        .expect("confirmed-local localhost resolves")
        .collect();
    assert!(!addrs.is_empty());
    assert!(
        addrs.iter().all(|a| a.ip().is_loopback()),
        "localhost answers are loopback: {addrs:?}"
    );
}

// ---------------------------------------------------------------------
// Localhost dev flow preserved (user-typed 127.0.0.1 install+catalog)
// ---------------------------------------------------------------------

#[tokio::test]
async fn localhost_dev_flow_install_and_catalog() {
    let server = Mock::start();
    server.set(
        "/manifest.json",
        Resp::json(manifest_json(
            "org.example.dev",
            "1.0.0",
            r#"["catalog","meta"]"#,
            "{}",
        )),
    );
    server.set("/catalog/movie/top.json", Resp::json(CATALOG_JSON));
    let svc = service();
    let info = svc
        .install_extension(&server.url("/manifest.json"))
        .await
        .expect("user-typed 127.0.0.1 addon installs");
    assert!(info.enabled());
    let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    assert_eq!(page.entries().count(), 1, "dev catalog returns entries");
    assert!(
        page.errors().is_empty(),
        "no row errors: {:?}",
        page.errors()
    );
}

// ---------------------------------------------------------------------
// Perf: current catalog fixture fetch p95 (no before/after possible —
// the pack already landed; see docs/SECURITY_VERIFICATION.md).
// Cache TTL 0 forces a network fetch on every catalogs() call.
// ---------------------------------------------------------------------

#[tokio::test]
async fn perf_catalog_fixture_fetch_p95() {
    let server = Mock::start();
    // Four addons on one mock origin (distinct paths/ids) to exercise
    // fan-out; each serves one catalog of 100 previews.
    let metas: Vec<String> = (0..100)
        .map(|i| {
            format!(
                r#"{{"id":"tt{i:07}","type":"movie","name":"Proof Film {i}","releaseInfo":"2001"}}"#
            )
        })
        .collect();
    let catalog = format!(r#"{{"metas":[{}]}}"#, metas.join(","));
    for n in 0..4 {
        server.set(
            &format!("/a{n}/manifest.json"),
            Resp::json(manifest_json(
                &format!("org.example.perf{n}"),
                "1.0.0",
                r#"["catalog"]"#,
                "{}",
            )),
        );
        server.set(
            &format!("/a{n}/catalog/movie/top.json"),
            Resp::json(catalog.clone()),
        );
    }
    let svc = MetadataService::with_config(
        Database::open_in_memory().unwrap(),
        MetadataServiceConfig {
            catalog_ttl: Duration::ZERO,
            ..MetadataServiceConfig::default()
        },
    )
    .unwrap();
    for n in 0..4 {
        svc.install_extension(&server.url(&format!("/a{n}")))
            .await
            .unwrap();
    }
    // Warm up (client construction, connection paths).
    for _ in 0..5 {
        svc.catalogs(&CatalogQuery::browse()).await.unwrap();
    }
    let mut samples: Vec<Duration> = Vec::new();
    for _ in 0..50 {
        let start = Instant::now();
        let page = svc.catalogs(&CatalogQuery::browse()).await.unwrap();
        samples.push(start.elapsed());
        assert_eq!(page.entries().count(), 400);
        assert!(page.rows.iter().all(|r| !r.from_cache));
    }
    samples.sort();
    let p50 = samples[samples.len() / 2];
    let p95 = samples[(samples.len() * 95).div_ceil(100) - 1];
    println!(
        "perf: catalog fixture fetch (4 addons x 100 previews, uncached) p50={p50:?} p95={p95:?} max={:?} n={}",
        samples.last().unwrap(),
        samples.len()
    );
    assert!(
        p95 < Duration::from_secs(1),
        "fixture p95 too slow: {p95:?}"
    );
}

// ---------------------------------------------------------------------
// Extra adversarial probes beyond the named acceptance tests
// ---------------------------------------------------------------------

#[tokio::test]
async fn v2_artwork_redirect_to_loopback_refused_victim_never_hit() {
    // Even with the explicit dev allowance for the *initial* loopback
    // poster URL, a redirect to a different loopback service (victim)
    // must be refused before dialing: the image client is public-class.
    use lighthouse_metadata::ImageCacheConfig;
    let victim = Mock::start();
    victim.set("/admin/poster.jpg", Resp::status(200));
    let origin = Mock::start();
    origin.set(
        "/poster.jpg",
        Resp::redirect(format!(
            "http://127.0.0.1:{}/admin/poster.jpg",
            victim.port()
        )),
    );
    let dir = temp_dir("v2-art");
    let cache = ImageCache::with_config(
        &dir,
        ImageCacheConfig {
            allow_local_http: true,
            ..ImageCacheConfig::default()
        },
    )
    .unwrap();
    assert!(
        cache.fetch(&origin.url("/poster.jpg")).await.is_err(),
        "artwork redirect to another loopback service must be refused"
    );
    assert_eq!(victim.total_hits(), 0, "artwork redirect victim dialed");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn v3_refresh_resource_scope_widening_requires_reconsent() {
    // String-form resource inherits manifest types + idPrefixes
    // (movie / tt only). Object-form without idPrefixes matches ALL
    // ids, and explicit types can widen movie -> movie+series. A
    // refresh making that form change widens what the addon will be
    // queried for; it must require re-consent like adding a resource.
    let server = Mock::start();
    server.set(
        "/manifest.json",
        Resp::json(
            r#"{"id":"org.example.widen","version":"1.0.0","name":"Widen",
                "resources":["catalog","stream"],"types":["movie"],
                "idPrefixes":["tt"],
                "catalogs":[{"type":"movie","id":"top"}]}"#,
        ),
    );
    let svc = service();
    let info = svc.install_extension(&server.url("")).await.unwrap();
    let manifest = info.manifest.as_ref().unwrap();
    assert!(manifest.supports("stream", "movie", Some("tt123")));
    assert!(!manifest.supports("stream", "movie", Some("tmdb:42")));
    assert!(!manifest.supports("stream", "series", Some("tt123")));

    server.set(
        "/manifest.json",
        Resp::json(
            r#"{"id":"org.example.widen","version":"2.0.0","name":"Widen",
                "resources":["catalog",
                             {"name":"stream","types":["movie","series"]}],
                "types":["movie","series"],"idPrefixes":["tt"],
                "catalogs":[{"type":"movie","id":"top"}]}"#,
        ),
    );
    let err = svc
        .refresh_extension("org.example.widen")
        .await
        .expect_err("resource scope widening must require re-consent");
    assert!(
        matches!(err, ServiceError::ReconsentRequired { .. }),
        "expected ReconsentRequired, got {err:?}"
    );
    let stored = svc.get_extension("org.example.widen").unwrap().unwrap();
    assert_eq!(stored.version(), "1.0.0", "widened manifest not stored");
    assert!(
        !stored
            .manifest
            .as_ref()
            .unwrap()
            .supports("stream", "series", Some("tmdb:42")),
        "stored scope unchanged"
    );
}

#[test]
fn v7_startup_purge_removes_expired_cache() {
    // Original V7 companion finding: purge_expired_cache was never
    // called in production. Service construction must purge expired
    // rows (and keep fresh ones).
    let db = Database::open_in_memory().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    db.put_cached_metadata("expired-key", &serde_json::json!(1), now - 100, now - 1)
        .unwrap();
    db.put_cached_metadata("fresh-key", &serde_json::json!(2), now, now + 3600)
        .unwrap();
    let svc = MetadataService::new(db).unwrap();
    let db = svc.database();
    let db = db.lock().unwrap();
    assert!(
        db.get_cached_metadata("expired-key", now)
            .unwrap()
            .is_none(),
        "expired row purged at startup"
    );
    assert!(
        db.get_cached_metadata("fresh-key", now).unwrap().is_some(),
        "fresh row kept"
    );
}

// ---------------------------------------------------------------------
// Team 16 — security egress adversarial re-verification (V1-V9
// residuals). Pre-fix, these tests did not compile: `AddonClient::
// get()` returned a bare `RequestBuilder` with no initial-URL
// validation at all, `fetch_json_with_class` on a base-scoped
// confirmed-local client validated only the trust class (any local
// origin passed), and `fetch_manifest_with_class` accepted a logo
// on another local origin. The hardened client must scope its
// initial URL itself — egress safety cannot rest on every caller
// validating first.
// ---------------------------------------------------------------------

#[tokio::test]
async fn t16_hardened_client_initial_url_scoped_to_base() {
    let victim = Mock::start();
    victim.set("/admin", Resp::json(r#"{"secret":true}"#));
    let victim_url = url::Url::parse(&victim.url("/admin")).unwrap();

    // Public client: the streaming escape hatch refuses loopback
    // pre-dial, exactly like fetch_json does.
    let public = build_client_for(TrustClass::Public).unwrap();
    assert!(
        public.get(victim_url.clone()).is_err(),
        "public client get() must refuse a loopback initial URL"
    );
    assert!(
        public
            .get(url::Url::parse("https://cdn.example.org/poster.jpg").unwrap())
            .is_ok(),
        "public client get() still allows global https"
    );
    assert_eq!(victim.total_hits(), 0, "victim dialed via public get()");

    // Base-scoped confirmed-local client: same-origin works, a
    // different local origin (another service on the LAN/loopback)
    // is refused pre-dial for both JSON and streaming GETs. The
    // grant covers the origin the user typed, nothing else.
    let addon = Mock::start();
    addon.set("/catalog/movie/top.json", Resp::json(CATALOG_JSON));
    let base = url::Url::parse(&format!("http://127.0.0.1:{}", addon.port())).unwrap();
    let local = build_client_for_base(&base, TrustClass::ConfirmedLocal).unwrap();

    let same: Result<serde_json::Value, _> = fetch_json_with_class(
        &local,
        &url::Url::parse(&addon.url("/catalog/movie/top.json")).unwrap(),
        TrustClass::ConfirmedLocal,
    )
    .await;
    assert!(same.is_ok(), "same-origin local JSON still works: {same:?}");

    let other: Result<serde_json::Value, _> =
        fetch_json_with_class(&local, &victim_url, TrustClass::ConfirmedLocal).await;
    assert!(
        other.is_err(),
        "base-scoped client must refuse JSON from another local origin"
    );
    assert!(
        local.get(victim_url).is_err(),
        "base-scoped client get() must refuse another local origin"
    );
    assert!(
        local
            .get(url::Url::parse(&addon.url("/poster.jpg")).unwrap())
            .is_ok(),
        "same-origin local artwork GET still allowed"
    );
    assert!(
        local
            .get(url::Url::parse("https://cdn.example.org/poster.jpg").unwrap())
            .is_ok(),
        "cross-origin global https artwork still allowed"
    );
    assert_eq!(victim.total_hits(), 0, "victim dialed via local client");
}

#[tokio::test]
async fn t16_manifest_artwork_scoped_to_base() {
    let victim = Mock::start();
    victim.set("/logo.png", Resp::status(200));

    let manifest_with_logo = |logo: &str| {
        format!(
            r#"{{"id":"org.example.t16","version":"1.0.0","name":"T16",
                "resources":["catalog"],"types":["movie"],
                "catalogs":[{{"type":"movie","id":"top"}}],"logo":"{logo}"}}"#
        )
    };

    // Confirmed-local addon whose logo sits on a *different* local
    // origin: the grant does not cover it, so the manifest is
    // refused at fetch/validate time (service install already
    // re-gated this; the transport entry point must too).
    let addon = Mock::start();
    addon.set(
        "/manifest.json",
        Resp::json(manifest_with_logo(&victim.url("/logo.png"))),
    );
    let base = url::Url::parse(&format!("http://127.0.0.1:{}", addon.port())).unwrap();
    let client = build_client_for_base(&base, TrustClass::ConfirmedLocal).unwrap();
    let refused = fetch_manifest_with_class(&client, &base, TrustClass::ConfirmedLocal).await;
    assert!(
        refused.is_err(),
        "other-origin local logo must refuse the manifest"
    );
    assert_eq!(victim.total_hits(), 0, "logo victim was dialed");

    // Same-origin local logo and a plain-http public logo
    // declaration (official addons ship those; fetch-time gate
    // still refuses plaintext) both remain acceptable.
    for logo in [
        addon.url("/logo.png"),
        "http://www.example.org/images/logo.png".to_owned(),
    ] {
        addon.set("/manifest.json", Resp::json(manifest_with_logo(&logo)));
        let accepted = fetch_manifest_with_class(&client, &base, TrustClass::ConfirmedLocal).await;
        assert!(accepted.is_ok(), "logo {logo} must validate: {accepted:?}");
    }
}

#[tokio::test]
async fn t16_oversized_json_streaming_cap_without_content_length() {
    // Chunked body with no Content-Length: only the streaming sum
    // can enforce the 4 MiB ceiling.
    let addon = Mock::start();
    let payload = format!(r#"{{"pad":"{}"}}"#, "a".repeat(4 * 1024 * 1024));
    let mut framed = Vec::new();
    for chunk in payload.as_bytes().chunks(64 * 1024) {
        framed.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        framed.extend_from_slice(chunk);
        framed.extend_from_slice(b"\r\n");
    }
    framed.extend_from_slice(b"0\r\n\r\n");
    addon.set(
        "/catalog/movie/top.json",
        Resp {
            status: 200,
            headers: vec![
                ("content-type".into(), "application/json".into()),
                ("transfer-encoding".into(), "chunked".into()),
            ],
            body: framed,
        },
    );
    let base = url::Url::parse(&format!("http://127.0.0.1:{}", addon.port())).unwrap();
    let client = build_client_for_base(&base, TrustClass::ConfirmedLocal).unwrap();
    let result: Result<serde_json::Value, _> = fetch_json_with_class(
        &client,
        &url::Url::parse(&addon.url("/catalog/movie/top.json")).unwrap(),
        TrustClass::ConfirmedLocal,
    )
    .await;
    assert!(
        matches!(result, Err(AddonError::ResponseTooLarge)),
        "oversized chunked JSON must hit the streaming cap, got {result:?}"
    );

    // Malformed JSON under the cap is a typed error, not a panic,
    // and deeply nested JSON cannot overflow the stack.
    addon.set("/catalog/movie/top.json", Resp::json("{not json"));
    let malformed: Result<serde_json::Value, _> = fetch_json_with_class(
        &client,
        &url::Url::parse(&addon.url("/catalog/movie/top.json")).unwrap(),
        TrustClass::ConfirmedLocal,
    )
    .await;
    assert!(matches!(malformed, Err(AddonError::InvalidJson(_))));

    let nested = "[".repeat(100_000);
    addon.set("/catalog/movie/top.json", Resp::json(nested));
    let deep: Result<serde_json::Value, _> = fetch_json_with_class(
        &client,
        &url::Url::parse(&addon.url("/catalog/movie/top.json")).unwrap(),
        TrustClass::ConfirmedLocal,
    )
    .await;
    assert!(deep.is_err(), "deeply nested JSON must error, not crash");
}

#[test]
fn t16_stream_subtitle_host_spelling_table() {
    // Spellings a downstream consumer (mpv, browser) might decode
    // differently from the validator: trailing-dot numerics,
    // percent-encoded hosts, NAT64-local-use, 6to4-embedded
    // metadata, Teredo, zone ids. All must classify Unsupported.
    let stream = |json: &str| -> Stream { serde_json::from_str(json).unwrap() };
    for host in [
        "0x7f000001.",
        "2130706433.",
        "127.1.",
        "0177.0.0.1.",
        "3232235521",  // 192.168.0.1 as one number
        "2852039166",  // 169.254.169.254 as one number
        "192.168.257", // short form -> 192.168.1.1
        "169.254.43518",
        "localhost.",
        "foo.localhost.",
        "nas.local.",
        "%6c%6f%63%61%6c%68%6f%73%74", // percent-encoded localhost
        "foo%2elocalhost",
        "127%2e0%2e0%2e1",
        "[64:ff9b:1::a9fe:a9fe]", // NAT64 local-use embedding metadata
        "[2002:a9fe:a9fe::1]",    // 6to4 embedding metadata
        "[2001::7f00:1]",         // Teredo
        "[fe80::1%25eth0]",       // zone id
        "[::ffff:7f00:1]",
    ] {
        let json = format!(r#"{{"url":"https://{host}/movie.mkv"}}"#);
        assert!(
            matches!(classify_stream(&stream(&json)), StreamClass::Unsupported(_)),
            "stream host {host} must be Unsupported"
        );
        let subtitle = Subtitle {
            id: "1".into(),
            url: format!("https://{host}/en.srt"),
            lang: "eng".into(),
            label: None,
            encoding: None,
            fps_milli: None,
            release_name: None,
            subtitle_file_name: None,
        };
        assert!(
            classify_subtitle(&subtitle).is_err(),
            "subtitle host {host} must be refused"
        );
    }
}

#[test]
fn t16_token_redaction_residual_shapes() {
    // C4 shapes: all-letter, all-digit and short token subdomains,
    // query tokens, and separator-joined bare tokens must not
    // survive redaction in URL or free-text form.
    for (raw, secret) in [
        (
            "https://mysecrettokenvalue.addons.example.org/manifest.json",
            "mysecrettokenvalue",
        ),
        (
            "https://1234567890123.addons.example.org/manifest.json",
            "1234567890123",
        ),
        ("https://abc123.addons.example.org/manifest.json", "abc123"),
        (
            "https://cdn.example.org/movie.mkv?token=SECRETTOKEN1234567890",
            "SECRETTOKEN1234567890",
        ),
        (
            "failed https://host.example.org/SECRETTOKEN1234567890/catalog/movie/top.json retry",
            "SECRETTOKEN1234567890",
        ),
    ] {
        assert!(
            !redact_url(raw).contains(secret),
            "redact_url leaked: {raw}"
        );
        assert!(
            !redact_text(raw).contains(secret),
            "redact_text leaked: {raw}"
        );
    }
    for bare in [
        "config abc123:def456token789xyz end",
        "config abc123token456!xyz789 end",
        "Bearer mysecrettokenvalue123456",
    ] {
        let redacted = redact_text(bare);
        assert!(
            !redacted.contains("def456token789xyz")
                && !redacted.contains("abc123token456")
                && !redacted.contains("mysecrettokenvalue123456"),
            "bare token leaked: {bare} -> {redacted}"
        );
    }
}

#[tokio::test]
async fn t16_subtitle_redirect_to_other_local_origin_refused() {
    // Same-origin local subtitle that redirects to a different
    // loopback service: the victim must never be dialed and
    // nothing may be cached.
    let victim = Mock::start();
    victim.set(
        "/en.srt",
        Resp {
            status: 200,
            headers: vec![("content-type".into(), "text/plain".into())],
            body: b"1\n00:00:01,000 --> 00:00:02,000\nsecret\n".to_vec(),
        },
    );
    let addon = Mock::start();
    addon.set("/en.srt", Resp::redirect(victim.url("/en.srt")));
    let base = url::Url::parse(&format!("http://127.0.0.1:{}", addon.port())).unwrap();
    let dir = temp_dir("t16-subtitle");
    let fetcher = SubtitleFetcher::new(&dir).unwrap();
    let subtitle = ResolvedSubtitle {
        addon_id: "org.example.t16".into(),
        addon_name: "T16".into(),
        also_from: Vec::new(),
        id: "1".into(),
        lang: "eng".into(),
        label: None,
        encoding: None,
        fps_milli: None,
        release_name: None,
        subtitle_file_name: None,
        url: url::Url::parse(&addon.url("/en.srt")).unwrap(),
    };
    let result = fetcher.fetch_plain(&subtitle, Some(&base)).await;
    assert!(
        result.is_err(),
        "cross-origin local subtitle redirect refused"
    );
    assert_eq!(victim.total_hits(), 0, "subtitle victim was dialed");
    std::fs::remove_dir_all(&dir).unwrap();
}
