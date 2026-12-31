//! Adversarial QA (Workstream G): malicious/broken addon payloads,
//! classification edge cases beyond the V1/V2/V9 security proofs.
//! `bug_*` tests assert current bad behavior so the suite stays green
//! while documenting the defect; `regression_*` tests pin the fixed
//! behavior for former `bug_*` defects (fixed in 288e806/0a39b46).

use std::net::IpAddr;

use lighthouse_addon::{
    catalog_url, classify_stream, classify_subtitle, is_global_ip, meta_url, redact_text,
    redact_url, stream_url, validate_base_url, validate_base_url_with_class,
    validate_egress_url_str, CatalogResponse, Manifest, Stream, StreamClass, Subtitle, TrustClass,
    UnsupportedReason,
};

fn manifest(extra: &str) -> Manifest {
    serde_json::from_str(&format!(
        r#"{{"id":"org.example.x","version":"1","name":"X",
            "resources":["catalog","meta","stream"],"types":["movie"],
            "catalogs":[{{"type":"movie","id":"top"}}]{extra}}}"#
    ))
    .unwrap()
}

#[test]
fn regression_manifest_validate_enforces_size_and_count_caps() {
    // Regression (was medium, streaming): a manifest (<=4 MiB on the
    // wire) could declare thousands of catalogs/resources/types and
    // validate() accepted it, so the service planned a fan-out job per
    // catalog; id/name/version had no length or control-char limits.
    // validate() now refuses each excess outright.
    let catalogs: Vec<String> = (0..5_000)
        .map(|i| format!(r#"{{"type":"movie","id":"c{i}"}}"#))
        .collect();
    let m: Manifest = serde_json::from_str(&format!(
        r#"{{"id":"{}","version":"1","name":"{}\u0000evil",
            "resources":[{}],"types":[{}],"catalogs":[{}]}}"#,
        "i".repeat(100_000),
        "n".repeat(100_000),
        vec!["\"catalog\""; 5_000].join(","),
        vec!["\"movie\""; 5_000].join(","),
        catalogs.join(",")
    ))
    .unwrap();
    assert!(m.validate().is_err());

    // Each cap bites on its own, not just in combination.
    let mut m = manifest("");
    assert!(m.validate().is_ok(), "baseline manifest is valid");
    m.id = "i".repeat(100_000);
    assert!(m.validate().is_err(), "oversized id");
    let mut m = manifest("");
    m.name = "evil\u{0}name".into();
    assert!(m.validate().is_err(), "control char in name");
    let mut m = manifest("");
    m.catalogs = (0..5_000)
        .map(|i| lighthouse_addon::CatalogDef {
            kind: "movie".into(),
            id: format!("c{i}"),
            name: String::new(),
            extra: Vec::new(),
        })
        .collect();
    assert!(m.validate().is_err(), "thousands of catalogs");
    let mut m = manifest("");
    m.resources = (0..5_000)
        .map(|_| lighthouse_addon::ResourceRef::Simple("catalog".into()))
        .collect();
    assert!(m.validate().is_err(), "thousands of resources");
    let mut m = manifest("");
    m.types = vec!["movie".into(); 5_000];
    assert!(m.validate().is_err(), "thousands of types");
}

#[test]
fn manifest_wrong_types_fail_whole_parse() {
    // Core identity fields fail closed; salvageable list fields are
    // dropped per-entry (landed during this audit). Pin both.
    for json in [
        r#"{"id":42,"version":"1","name":"X","resources":[],"types":[]}"#,
        // Missing required fields.
        r#"{"version":"1","name":"X","resources":["catalog"],"types":["movie"]}"#,
        r#"{}"#,
        r#"[]"#,
        r#"null"#,
    ] {
        assert!(serde_json::from_str::<Manifest>(json).is_err(), "{json}");
    }
    // A malformed resource entry is salvaged away, not fatal.
    let salvaged: Manifest = serde_json::from_str(
        r#"{"id":"x","version":"1","name":"X","resources":[42,"catalog"],"types":["movie"]}"#,
    )
    .unwrap();
    assert_eq!(salvaged.resources.len(), 1);
    // Wrong-typed adult hint salvages to true, not silently false.
    let adult: Manifest = serde_json::from_str(
        r#"{"id":"x","version":"1","name":"X","resources":["catalog"],
            "types":["movie"],"behaviorHints":{"adult":"true"}}"#,
    )
    .unwrap();
    assert!(adult.behavior_hints.adult);
    // Duplicate keys fail closed (serde duplicate-field), not last-wins.
    assert!(serde_json::from_str::<Manifest>(
        r#"{"id":"first","id":"second","version":"1","name":"X",
            "resources":["catalog"],"types":["movie"]}"#
    )
    .is_err());
}

#[test]
fn regression_catalog_kind_dotdot_stays_in_catalog_namespace() {
    // Regression (was medium, streaming): catalog `type` is
    // addon-controlled and was only checked non-empty. ".." is not
    // percent-encoded (dots are unreserved), and Url::set_path
    // normalized the dot segment, so the request left /catalog/
    // entirely — under a config-token base it also escaped one level
    // toward the token root. Same for ".". Dot segments now become a
    // sentinel in the URL builders, and manifest validation refuses
    // them outright.
    let base = validate_base_url_with_class(
        "http://127.0.0.1:7000/SECRETTOKEN",
        TrustClass::ConfirmedLocal,
    )
    .unwrap();
    let url = catalog_url(&base, "..", "top", &[]);
    assert_eq!(url.path(), "/SECRETTOKEN/catalog/_dotdot_/top.json");
    let url = catalog_url(&base, ".", "top", &[]);
    assert_eq!(url.path(), "/SECRETTOKEN/catalog/_dot_/top.json");
    // A dot-segment catalog id with extras stands alone between
    // slashes, so it gets the sentinel too.
    let url = catalog_url(&base, "movie", "..", &[("skip", "0")]);
    assert_eq!(
        url.path(),
        "/SECRETTOKEN/catalog/movie/_dotdot_/skip=0.json"
    );
    // IDs without extras are safe only because ".json" is appended.
    assert_eq!(
        meta_url(&base, "movie", "..").path(),
        "/SECRETTOKEN/meta/movie/...json"
    );
    assert_eq!(
        stream_url(&base, "movie", "../admin").path(),
        "/SECRETTOKEN/stream/movie/..%2Fadmin.json"
    );
    // And a manifest declaring such a catalog no longer validates.
    let m: Manifest = serde_json::from_str(
        r#"{"id":"x","version":"1","name":"X","resources":["catalog"],
            "types":[".."],"catalogs":[{"type":"..","id":"top"}]}"#,
    )
    .unwrap();
    assert!(m.validate().is_err());
}

#[test]
fn search_extra_cannot_inject_arguments_or_path() {
    let base = validate_base_url("https://addons.example.org").unwrap();
    let url = catalog_url(
        &base,
        "movie",
        "top",
        &[("search", "a&skip=9999/../../admin?x=1#frag")],
    );
    let path = url.path();
    assert!(!path.contains("skip=9999"), "{path}");
    assert!(!path.contains("/admin"), "{path}");
    assert!(url.query().is_none() && url.fragment().is_none());
}

#[test]
fn supports_empty_prefix_matches_everything_and_case_matters() {
    let mut m = manifest(r#","idPrefixes":[""]"#);
    assert!(m.supports("meta", "movie", Some("anything-at-all")));
    m.id_prefixes = Some(vec!["TT".into()]);
    assert!(
        !m.supports("meta", "movie", Some("tt123")),
        "case-sensitive"
    );
    assert!(!m.supports("META", "movie", Some("tt123")));
    assert!(!m.supports("meta", "Movie", Some("tt123")));
}

#[test]
fn catalog_salvage_skips_bad_items_but_not_bad_shape() {
    let resp: CatalogResponse = serde_json::from_str(
        r#"{"metas":[
            {"id":"tt1","type":"movie","name":"Good"},
            {"id":"tt2","type":"movie"},
            {"id":42,"type":"movie","name":"Bad id"},
            {"id":"tt3","type":"movie","name":"Bad genres","genres":"Drama"},
            {"id":"tt4","type":"movie","name":"Bad poster","poster":42},
            null, "junk", 42,
            {"id":"tt5","type":"movie","name":"Also good","releaseInfo":true}
        ]}"#,
    )
    .unwrap();
    let ids: Vec<&str> = resp.metas.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        ["tt1", "tt3"],
        "bare-string genres retained as a one-entry list (D-6)"
    );
    assert_eq!(resp.metas[1].genres, ["Drama"]);
    for json in [r#"{}"#, r#"{"metas":null}"#, r#"{"metas":{}}"#, r#"[]"#] {
        assert!(
            serde_json::from_str::<CatalogResponse>(json).is_err(),
            "{json}"
        );
    }
}

#[test]
fn flexible_string_absurd_numbers() {
    let resp: CatalogResponse = serde_json::from_str(
        r#"{"metas":[{"id":"tt1","type":"movie","name":"X",
                      "releaseInfo":1e30,"imdbRating":-0.0}]}"#,
    )
    .unwrap();
    // 1e30 saturates through `as i64`; downstream year parse finds no
    // plausible year in the digit string, rating -0.0 is in range.
    assert!(resp.metas[0].release_info.as_deref().unwrap().len() >= 19);
}

fn stream(json: &str) -> Stream {
    serde_json::from_str(json).unwrap()
}

#[test]
fn regression_bad_url_falls_through_to_good_external() {
    // Regression (was low, streaming): priority was url > externalUrl >
    // infoHash > ytId with no fallthrough, so a broken/private `url`
    // hid a perfectly good external link. A gate failure now falls
    // through to the next source; if every URL source fails, the
    // first (`url`) reason is still the one reported.
    let s = stream(
        r#"{"url":"https://127.0.0.1/movie.mkv",
            "externalUrl":"https://example.org/watch"}"#,
    );
    match classify_stream(&s) {
        StreamClass::External(url) => assert_eq!(url.as_str(), "https://example.org/watch"),
        other => panic!("expected External fallthrough, got {other:?}"),
    }
    // Unparseable and wrong-scheme `url`s fall through the same way.
    for bad_url in ["not a url", "ftp://cdn.example.org/movie.mkv"] {
        let s = stream(&format!(
            r#"{{"url":"{bad_url}","externalUrl":"https://example.org/watch"}}"#
        ));
        assert!(
            matches!(classify_stream(&s), StreamClass::External(_)),
            "{bad_url}"
        );
    }
    // Fallthrough continues past a bad externalUrl to infoHash/ytId.
    let s = stream(r#"{"url":"https://127.0.0.1/movie.mkv","infoHash":"abc123"}"#);
    assert!(matches!(
        classify_stream(&s),
        StreamClass::Unsupported(UnsupportedReason::Torrent)
    ));
    let s = stream(
        r#"{"url":"https://127.0.0.1/movie.mkv",
            "externalUrl":"https://127.0.0.1/watch","ytId":"dQw4w9WgXcQ"}"#,
    );
    assert!(matches!(
        classify_stream(&s),
        StreamClass::Unsupported(UnsupportedReason::YouTube)
    ));
    // Everything fails: the first (`url`) reason is reported, exactly
    // as if the bad externalUrl had not been sent.
    let both_bad = stream(
        r#"{"url":"https://127.0.0.1/movie.mkv",
            "externalUrl":"https://192.168.1.10/watch"}"#,
    );
    let url_only = stream(r#"{"url":"https://127.0.0.1/movie.mkv"}"#);
    assert_eq!(classify_stream(&both_bad), classify_stream(&url_only));
    // A good `url` still wins over a good externalUrl (priority kept),
    // and a bad externalUrl alone keeps its own reason.
    let s = stream(
        r#"{"url":"https://cdn.example.org/movie.mkv",
            "externalUrl":"https://example.org/watch"}"#,
    );
    assert!(matches!(classify_stream(&s), StreamClass::Playable(_)));
    let s = stream(r#"{"externalUrl":"https://127.0.0.1/watch"}"#);
    assert!(matches!(
        classify_stream(&s),
        StreamClass::Unsupported(UnsupportedReason::Egress(_))
    ));
    // Empty-string sources skip (fixed during the original audit).
    let s = stream(r#"{"infoHash":""}"#);
    assert!(matches!(
        classify_stream(&s),
        StreamClass::Unsupported(UnsupportedReason::MissingSource)
    ));
    let s = stream(r#"{"url":""}"#);
    assert!(matches!(classify_stream(&s), StreamClass::Unsupported(_)));
    let s = stream(r#"{"url":"   https://cdn.example.org/m.mkv   "}"#);
    // Leading/trailing whitespace: Url::parse trims, so this is Playable.
    assert!(matches!(classify_stream(&s), StreamClass::Playable(_)));
}

#[test]
fn classify_stream_url_spelling_attacks() {
    for (json, playable) in [
        (r#"{"url":"https://@cdn.example.org/m.mkv"}"#, true), // empty userinfo
        (r#"{"url":"https://cdn.example.org./m.mkv"}"#, true), // trailing dot
        (
            r#"{"url":"https://cdn.example.org/m.mkv#token=secret"}"#,
            true,
        ),
        (r#"{"url":"HTTPS://CDN.EXAMPLE.ORG/m.mkv"}"#, true),
        (r#"{"url":"https://cdn.example.org:443/m.mkv"}"#, true),
        (r#"{"url":"https://cdn.example.org:0443/m.mkv"}"#, true),
        (r#"{"url":"https://user@cdn.example.org/m.mkv"}"#, false),
        (
            r#"{"url":"https://cdn.example.org%2eattacker.example/m.mkv"}"#,
            true,
        ), // %2e in host -> subdomain of attacker.example
        (r#"{"url":"//cdn.example.org/m.mkv"}"#, false),
        (r#"{"url":"https:cdn.example.org/m.mkv"}"#, true), // WHATWG special-scheme fixup
        (r#"{"url":"https://[v1.fe80::a+en1]/m.mkv"}"#, false),
    ] {
        let class = classify_stream(&stream(json));
        assert_eq!(
            matches!(class, StreamClass::Playable(_)),
            playable,
            "{json} -> {class:?}"
        );
    }
    // Tab/newline inside the URL are stripped by the WHATWG parser:
    // the dialed host differs from the displayed string.
    let s = stream("{\"url\":\"https://cdn.exam\\tple.org/m.mkv\"}");
    match classify_stream(&s) {
        StreamClass::Playable(url) => assert_eq!(url.host_str(), Some("cdn.example.org")),
        other => panic!("expected playable after tab strip, got {other:?}"),
    }
}

#[test]
fn subtitle_classification_edges() {
    let sub = |url: &str| Subtitle {
        id: "1".into(),
        url: url.into(),
        lang: "ara".into(),
        label: None,
        encoding: None,
        fps_milli: None,
        release_name: None,
        subtitle_file_name: None,
    };
    assert!(classify_subtitle(&sub("https://cdn.example.org/ar.srt")).is_ok());
    for bad in [
        "https://127.0.0.1/ar.srt",
        "http://cdn.example.org/ar.srt",
        "data:text/plain;base64,SGVsbG8=",
        "file:///etc/passwd",
        "",
    ] {
        assert!(classify_subtitle(&sub(bad)).is_err(), "{bad}");
    }
}

#[test]
fn regression_is_global_ip_excludes_documentation_v6_range() {
    // Regression (was low, streaming/security): 3fff::/20 is
    // documentation (RFC 9637) inside 2000::/3 and was treated as
    // global. Not dialable in practice, but the table claims
    // special-purpose completeness.
    assert!(!is_global_ip("3fff::1".parse::<IpAddr>().unwrap()));
    assert!(!is_global_ip(
        "3fff:0fff:ffff::1".parse::<IpAddr>().unwrap()
    ));
    // Just outside 3fff::/20 remains global.
    assert!(is_global_ip("3fff:1000::1".parse::<IpAddr>().unwrap()));
    // Neighbors that are correctly non-global / global:
    for (ip, global) in [
        ("2001:db8::1", false),
        ("2001::1", false),        // Teredo
        ("2002:7f00:1::1", false), // 6to4 loopback
        ("2002:0808:0808::1", true),
        ("2606:4700:4700::1111", true),
        ("8.8.8.8", true),
        ("192.0.0.1", false),
        ("192.0.2.1", false),
        ("198.97.38.1", true),
        ("240.0.0.1", false),
        ("255.255.255.255", false),
    ] {
        assert_eq!(is_global_ip(ip.parse().unwrap()), global, "{ip}");
    }
}

#[test]
fn egress_hostname_shape_attacks() {
    for (url, ok) in [
        ("https://example.org/x", true),
        ("https://example.org./x", true),
        ("https://foo_bar.example.org/x", true), // underscore: resolver will fail
        ("https://-bad-.example.org/x", true),
        ("https://example.local./x", false),
        ("https://localhost./x", false),
        ("https://a.b.localhost/x", false),
        ("https://home.arpa/x", false),
        ("https://x.home.arpa./x", false),
        ("https://intranet/x", false),
    ] {
        assert_eq!(
            validate_egress_url_str(url, TrustClass::Public).is_ok(),
            ok,
            "{url}"
        );
    }
    // Absurd label/total lengths pass shape validation (DNS fails later).
    let long = format!("https://{}.example.org/x", "a".repeat(300));
    assert!(validate_egress_url_str(&long, TrustClass::Public).is_ok());
}

#[test]
fn base_url_normalization_attacks() {
    for (raw, ok) in [
        ("https://example.org", true),
        ("https://example.org/manifest.json", true),
        ("https://example.org/MANIFEST.JSON", true), // not stripped; treated as base path
        ("https://example.org/manifest.json/extra", true),
        ("https://example.org/?token=1", false),
        ("https://example.org/#frag", false),
        ("https://user:pass@example.org", false),
        ("https://example.org:8443", false), // public class
        ("http://example.org", false),
        ("https://example.org/%2e%2e/%2e%2e", true),
        ("", false),
        ("   ", false),
        ("example.org", false),
    ] {
        assert_eq!(validate_base_url(raw).is_ok(), ok, "{raw}");
    }
    let base = validate_base_url("https://example.org/%2e%2e/%2e%2e").unwrap();
    assert_eq!(base.path(), "/", "dot segments normalized by parser");
}

#[test]
fn regression_redaction_masks_token_subdomain_and_short_catalog_id() {
    // Regression (was low, streaming/security): redaction preserved
    // the origin, so a config token used as a subdomain label
    // survived; likewise a short (<16 char) token as a catalog id
    // segment was kept verbatim. Both are now masked, while ordinary
    // host labels and plain catalog ids survive for diagnosis.
    let redacted = redact_url("https://SECRETTOKEN1234567890.addons.example.org/manifest.json");
    assert!(
        !redacted.to_ascii_lowercase().contains("secrettoken"),
        "token subdomain leaked: {redacted}"
    );
    assert!(redacted.contains("addons.example.org"), "{redacted}");
    let redacted = redact_url("https://addons.example.org/catalog/movie/abc123token.json");
    assert!(!redacted.contains("abc123token"), "{redacted}");
    assert!(redacted.contains("/catalog/movie/….json"), "{redacted}");
    assert_eq!(
        redact_url("https://addons.example.org/catalog/movie/top.json"),
        "https://addons.example.org/catalog/movie/top.json"
    );
    // The common shapes still redact:
    let redacted = redact_text(
        "GET https://addons.example.org/SECRETTOKEN1234567890abcdef/catalog/movie/top.json failed",
    );
    assert!(!redacted.contains("SECRETTOKEN"), "{redacted}");
}
