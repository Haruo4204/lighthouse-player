//! Client support for the public Stremio addon protocol.
//!
//! Clean-room implementation written from protocol facts (see
//! `docs/TECHNICAL_AUDIT.md`); no upstream code is copied. An addon is an
//! HTTPS JSON service exposing `/manifest.json` plus `catalog`, `meta`,
//! `stream`, and `subtitles` resources. This crate provides the serde
//! types, manifest/base-URL validation, URL building, a hardened HTTP
//! client, and the MVP stream-playability policy.

pub mod egress;
pub mod redact;
mod transport;
mod types;

pub use redact::{redact_host, redact_origin, redact_text, redact_url};

pub use egress::{
    build_client_for, build_client_for_base, build_client_for_public_or_loopback_artwork,
    class_for_addon_supplied_url, is_global_ip, trust_class_for_base, url_requires_local_grant,
    validate_addon_supplied_url, validate_egress_url, validate_egress_url_str, EgressError,
    FilteringResolver, TrustClass, MAX_CONCURRENT_DNS_LOOKUPS, MAX_QUEUED_DNS_LOOKUPS,
};
pub use transport::{
    build_client, catalog_url, classify_stream, classify_stream_for, classify_subtitle,
    classify_subtitle_for, fetch_api_json, fetch_json, fetch_json_with_class,
    fetch_json_with_timeout, fetch_manifest, fetch_manifest_with_class, manifest_url, meta_url,
    stream_url, subtitles_url, subtitles_url_with_extra, validate_base_url,
    validate_base_url_with_class, AddonClient, AddonError, HttpError, HttpErrorKind, StreamClass,
    UnsupportedReason, CATALOG_PAGE_SIZE, MAX_CATALOG_EXTRAS, MAX_CATALOG_EXTRA_OPTIONS,
    MAX_CONFIG_KEY_CHARS, MAX_CONFIG_OPTIONS, MAX_CONFIG_OPTIONS_BYTES, MAX_CONFIG_TITLE_CHARS,
    MAX_CONFIG_TYPE_CHARS, MAX_MANIFEST_CATALOGS_VALIDATED, MAX_MANIFEST_CONFIG_FIELDS,
    MAX_MANIFEST_DESCRIPTION_CHARS, MAX_MANIFEST_ID_CHARS, MAX_MANIFEST_ID_PREFIXES,
    MAX_MANIFEST_NAME_CHARS, MAX_MANIFEST_RESOURCES_VALIDATED, MAX_MANIFEST_RETAINED_BYTES,
    MAX_MANIFEST_TYPES, MAX_MANIFEST_VERSION_CHARS, MAX_REDIRECTS, MAX_RESPONSE_BYTES,
    MAX_RETAINED_EXTRA_FIELDS, MAX_RETAINED_JSON_BYTES, REQUEST_TIMEOUT,
};
pub use types::{
    AddonCatalogDef, BehaviorHints, CacheHints, CatalogDef, CatalogExtraDef, CatalogResponse,
    ConfigField, Manifest, MetaBehaviorHints, MetaDetail, MetaLink, MetaPreview, MetaResponse,
    ProxyHeaders, ResourceRef, Stream, StreamBehaviorHints, StreamResponse, Subtitle,
    SubtitlesResponse, Video, MAX_CATALOG_METAS, MAX_MANIFEST_CATALOGS, MAX_MANIFEST_RESOURCES,
    MAX_STREAMS, MAX_SUBTITLES, MAX_VIDEOS,
};

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST_JSON: &str = r#"{
        "id": "org.example.cinema",
        "version": "1.2.3",
        "name": "Example Cinema",
        "description": "A realistic test addon",
        "resources": [
            "catalog",
            {"name": "meta", "types": ["movie", "series"], "idPrefixes": ["tt"]},
            {"name": "stream", "types": ["movie", "series"]},
            "subtitles"
        ],
        "types": ["movie", "series"],
        "idPrefixes": ["tt"],
        "catalogs": [
            {"type": "movie", "id": "top", "name": "Top Movies",
             "extra": [{"name": "genre", "options": ["Drama", "Comedy"]},
                       {"name": "skip"}]},
            {"type": "series", "id": "search", "name": "Search",
             "extra": [{"name": "search", "isRequired": true}]}
        ],
        "background": "https://example.org/bg.jpg",
        "logo": "https://example.org/logo.png",
        "behaviorHints": {"configurable": true, "adult": false, "p2p": false},
        "someFutureField": {"ignored": true}
    }"#;

    fn manifest() -> Manifest {
        serde_json::from_str(MANIFEST_JSON).expect("fixture parses")
    }

    #[test]
    fn parses_realistic_manifest() {
        let m = manifest();
        assert_eq!(m.id, "org.example.cinema");
        assert_eq!(m.catalogs.len(), 2);
        assert!(m.behavior_hints.configurable);
        assert!(!m.behavior_hints.configuration_required);
        assert!(m.catalogs[1].requires_search());
        assert!(m.catalogs[0].supports_extra("genre"));
        m.validate().expect("fixture is valid");
    }

    #[test]
    fn resource_string_and_object_forms() {
        let m = manifest();
        assert!(matches!(m.resources[0], ResourceRef::Simple(_)));
        assert_eq!(m.resources[0].name(), "catalog");
        assert_eq!(m.resources[0].types(), None);
        assert_eq!(m.resources[1].name(), "meta");
        assert_eq!(
            m.resources[1].types(),
            Some(&["movie".into(), "series".into()][..])
        );
        assert_eq!(m.resources[1].id_prefixes(), Some(&["tt".into()][..]));

        // String form inherits manifest types; object form filters by prefix.
        assert!(m.supports("catalog", "movie", Some("anything")));
        assert!(m.supports("meta", "movie", Some("tt1234567")));
        assert!(!m.supports("meta", "movie", Some("yt_id:abc")));
        assert!(!m.supports("meta", "channel", Some("tt1234567")));
        // Stream object form has no idPrefixes: matches ALL ids, it does
        // NOT inherit the manifest-level ["tt"].
        assert!(m.supports("stream", "series", Some("tt1234567:1:2")));
        assert!(m.supports("stream", "series", Some("local:1")));
        assert!(m.supports("stream", "series", Some("tmdb:42")));
    }

    #[test]
    fn protocol_object_form_without_idprefixes_matches_all_ids() {
        // Invented example addon: manifest prefixes ["tt"], one resource
        // in each form.
        let m: Manifest = serde_json::from_str(
            r#"{
                "id": "org.example.prefixes",
                "version": "1.0.0",
                "name": "Example Prefixes",
                "resources": [
                    "meta",
                    {"name": "stream", "types": ["movie"]},
                    {"name": "subtitles", "types": ["movie"], "idPrefixes": ["tt"]}
                ],
                "types": ["movie"],
                "idPrefixes": ["tt"],
                "catalogs": []
            }"#,
        )
        .expect("fixture parses");
        m.validate().expect("fixture is valid");

        // String form inherits manifest prefixes.
        assert!(m.supports("meta", "movie", Some("tt1234567")));
        assert!(!m.supports("meta", "movie", Some("tmdb:42")));
        // Object form without idPrefixes matches all ids.
        assert!(m.supports("stream", "movie", Some("tt1234567")));
        assert!(m.supports("stream", "movie", Some("tmdb:42")));
        assert!(m.supports("stream", "movie", Some("anything-at-all")));
        // Object form with idPrefixes filters by them.
        assert!(m.supports("subtitles", "movie", Some("tt1234567")));
        assert!(!m.supports("subtitles", "movie", Some("tmdb:42")));
        // Type filtering still applies to the match-all object form.
        assert!(!m.supports("stream", "series", Some("tmdb:42")));

        // An empty `idPrefixes: []` means all IDs (stremio-core
        // semantics), never no IDs. (Validation still refuses the
        // empty-list spelling at install; `supports` must not
        // silently invert its meaning for stored manifests.)
        let mut m = m;
        m.id_prefixes = Some(Vec::new());
        assert!(m.supports("meta", "movie", Some("tmdb:42")));
    }

    #[test]
    fn protocol_minimal_example_manifest_parses() {
        // Shape of the protocol's minimal example: catalog entries carry
        // only type/id (no name), string-form resources, no extras.
        // Invented example addon, not a real provider.
        let m: Manifest = serde_json::from_str(
            r#"{
                "id": "org.example.minimal",
                "version": "1.0.0",
                "name": "Example Minimal",
                "description": "Minimal example addon",
                "resources": ["catalog", "meta"],
                "types": ["movie"],
                "catalogs": [{"type": "movie", "id": "top"}]
            }"#,
        )
        .expect("minimal example parses");
        m.validate().expect("minimal example validates");
        assert_eq!(m.catalogs.len(), 1);
        assert_eq!(m.catalogs[0].name, "");
        assert_eq!(m.catalogs[0].display_name(), "top");

        // Explicit empty/whitespace names are equally acceptable.
        for name in ["", "   "] {
            let json = format!(
                r#"{{"id":"org.example.minimal","version":"1.0.0","name":"Example Minimal",
                    "resources":["catalog"],"types":["movie"],
                    "catalogs":[{{"type":"movie","id":"top","name":"{name}"}}]}}"#
            );
            let m: Manifest = serde_json::from_str(&json).expect("parses");
            m.validate().expect("empty catalog name validates");
            assert_eq!(m.catalogs[0].display_name(), "top");
        }
    }

    #[test]
    fn manifest_md_example_manifest_parses() {
        // Shape of the manifest.md documentation example: object-form
        // resources, a catalog with extra args and no name, behavior
        // hints. Invented example addon, not a real provider.
        let m: Manifest = serde_json::from_str(
            r#"{
                "id": "org.example.documented",
                "version": "1.0.0",
                "name": "Example Documented",
                "description": "Documentation example addon",
                "resources": [
                    "catalog",
                    {"name": "meta", "types": ["movie", "series"], "idPrefixes": ["tt"]},
                    {"name": "stream", "types": ["movie", "series"]}
                ],
                "types": ["movie", "series"],
                "idPrefixes": ["tt"],
                "catalogs": [
                    {"type": "movie", "id": "top",
                     "extra": [{"name": "genre", "options": ["Drama"]}, {"name": "skip"}]},
                    {"type": "series", "id": "search", "name": "Search",
                     "extra": [{"name": "search", "isRequired": true}]}
                ],
                "behaviorHints": {"configurable": false}
            }"#,
        )
        .expect("manifest.md example parses");
        m.validate().expect("manifest.md example validates");
        assert_eq!(m.catalogs[0].display_name(), "top");
        assert_eq!(m.catalogs[1].display_name(), "Search");
    }

    #[test]
    fn manifest_config_addon_catalogs_epg_provider_round_trip() {
        let json = r#"{
            "id": "org.example.retained",
            "version": "1.0.0",
            "name": "Example Retained",
            "resources": ["catalog"],
            "types": ["movie", "tv"],
            "catalogs": [{"type": "tv", "id": "guide"}],
            "config": [
                {"key": "apiKey", "type": "password", "title": "API key",
                 "required": true, "futureHint": {"nested": [1, 2]}},
                {"key": "quality", "type": "select", "default": "hd",
                 "options": ["sd", "hd"]}
            ],
            "addonCatalogs": [
                {"type": "movie", "id": "other-top", "name": "Other Top",
                 "futureField": "kept"}
            ],
            "epgProvider": true,
            "behaviorHints": {"configurable": true, "epgProvider": true}
        }"#;
        let m: Manifest = serde_json::from_str(json).expect("parses");
        m.validate().expect("validates");
        assert_eq!(m.config.len(), 2);
        assert_eq!(m.config[0].key, "apiKey");
        assert_eq!(m.config[0].kind, "password");
        assert_eq!(m.config[0].required, Some(true));
        assert_eq!(
            m.config[0].extra.get("futureHint"),
            Some(&serde_json::json!({"nested": [1, 2]}))
        );
        assert_eq!(m.config[1].default_value, Some(serde_json::json!("hd")));
        assert_eq!(m.addon_catalogs.len(), 1);
        assert_eq!(m.addon_catalogs[0].id, "other-top");
        assert_eq!(
            m.addon_catalogs[0].extra.get("futureField"),
            Some(&serde_json::json!("kept"))
        );
        assert_eq!(m.epg_provider, Some(serde_json::json!(true)));
        assert!(m.behavior_hints.epg_provider);

        // Round-trip: every retained field survives serialize + reparse
        // with identical values.
        let serialized = serde_json::to_value(&m).expect("serializes");
        assert_eq!(serialized["config"][0]["futureHint"]["nested"][1], 2);
        assert_eq!(serialized["addonCatalogs"][0]["futureField"], "kept");
        assert_eq!(serialized["epgProvider"], true);
        assert_eq!(serialized["behaviorHints"]["epgProvider"], true);
        let reparsed: Manifest = serde_json::from_value(serialized).expect("reparses");
        assert_eq!(reparsed, m);
    }

    #[test]
    fn catalog_salvages_malformed_meta_items() {
        let resp: CatalogResponse = serde_json::from_str(
            r#"{"metas":[
                {"id":"tt1","type":"movie","name":"Good One"},
                {"id":123,"type":"movie","name":"Wrong-typed id"},
                {"type":"movie","name":"Missing id"},
                "not an object",
                null,
                {"id":"tt2","type":"movie","name":"Good Two"}
            ],"cacheMaxAge":60}"#,
        )
        .expect("one malformed item must not fail the whole catalog");
        let ids: Vec<&str> = resp.metas.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["tt1", "tt2"]);
        assert_eq!(resp.cache.cache_max_age, Some(60));

        // A metas value that is not an array is still a hard error.
        assert!(serde_json::from_str::<CatalogResponse>(r#"{"metas":{"id":"tt1"}}"#).is_err());
        assert!(serde_json::from_str::<CatalogResponse>(r#"{}"#).is_err());
    }

    #[test]
    fn rejects_invalid_manifests() {
        let mut m = manifest();
        m.id = "  ".into();
        assert!(matches!(m.validate(), Err(AddonError::EmptyField("id"))));

        let mut m = manifest();
        m.name.clear();
        assert!(matches!(m.validate(), Err(AddonError::EmptyField("name"))));

        let mut m = manifest();
        m.resources.clear();
        assert!(matches!(m.validate(), Err(AddonError::EmptyResources)));

        // Empty manifest types is only invalid when no resource
        // declares types either (see the StremThru-shaped case in
        // `empty_manifest_types_with_typed_resources_validates`).
        let mut m = manifest();
        m.types.clear();
        m.resources = vec![ResourceRef::Simple("catalog".into())];
        assert!(matches!(m.validate(), Err(AddonError::EmptyTypes)));

        let mut m = manifest();
        m.catalogs.push(m.catalogs[0].clone());
        assert!(matches!(
            m.validate(),
            Err(AddonError::DuplicateCatalog { .. })
        ));

        // Same catalog id under a different type is fine.
        let mut m = manifest();
        let mut dup = m.catalogs[0].clone();
        dup.kind = "series".into();
        m.catalogs.push(dup);
        m.validate().expect("same id, different type is allowed");

        let mut m = manifest();
        m.logo = Some("ftp://example.org/logo.png".into());
        assert!(matches!(
            m.validate(),
            Err(AddonError::InvalidManifestUrl { field: "logo", .. })
        ));

        // Missing required field fails at parse time.
        let bad = r#"{"version":"1","name":"x","resources":["catalog"],"types":["movie"]}"#;
        assert!(serde_json::from_str::<Manifest>(bad).is_err());
    }

    #[test]
    fn empty_manifest_types_with_typed_resources_validates() {
        // Shape verified live 2026-12-28 (StremThru List,
        // unconfigured): `types: []`, `catalogs: []`, one object
        // resource carrying its own types, configurationRequired.
        // Invented example addon, not the real provider.
        let m: Manifest = serde_json::from_str(
            r#"{
                "id": "org.example.lists",
                "version": "0.1.0",
                "name": "Example Lists",
                "resources": [{"name": "catalog", "types": ["movie", "series"]}],
                "types": [],
                "catalogs": [],
                "behaviorHints": {"configurable": true, "configurationRequired": true}
            }"#,
        )
        .expect("fixture parses");
        m.validate().expect("typed resource rescues empty types");
        assert!(m.behavior_hints.configuration_required);
        assert!(m.supports("catalog", "movie", None));
    }

    #[test]
    fn http_artwork_on_public_host_does_not_sink_manifest() {
        // Verified live 2026-12-28: the official OpenSubtitles v3
        // manifest declares an `http://` logo on a public host, and
        // rejecting it made the whole addon uninstallable. Artwork
        // is cosmetic and the fetch-time egress gate still refuses
        // plaintext, so the declaration validates.
        let mut m = manifest();
        m.logo = Some("http://www.example.org/images/logo.png".into());
        m.background = Some("http://cdn.example.org:80/bg.jpg".into());
        m.validate().expect("http public artwork validates");

        // Every other artwork rule still applies to `http` URLs:
        // private/loopback hosts, credentials, and custom ports
        // are refused exactly as their `https` forms are.
        for bad in [
            "http://127.0.0.1/logo.png",
            "http://192.168.1.1/logo.png",
            "http://2130706433/logo.png",
            "http://user:pass@cdn.example.org/logo.png",
            "http://cdn.example.org:8080/logo.png",
            "http://nas.local/logo.png",
        ] {
            let mut m = manifest();
            m.logo = Some(bad.into());
            assert!(
                matches!(
                    m.validate(),
                    Err(AddonError::InvalidManifestUrl { field: "logo", .. })
                ),
                "should reject {bad}"
            );
        }
    }

    #[test]
    fn base_url_validation() {
        assert!(validate_base_url("https://addon.example.org").is_ok());
        assert!(validate_base_url("https://addon.example.org/config-token").is_ok());
        // Default is TrustClass::Public: local bases need the
        // confirmed-local class (explicit user grant).
        assert!(validate_base_url("http://localhost:7000").is_err());
        assert!(validate_base_url("http://127.0.0.1:7000").is_err());
        assert!(validate_base_url("https://192.168.1.1").is_err());
        assert!(validate_base_url("https://169.254.169.254").is_err());
        assert!(validate_base_url("https://2130706433").is_err());
        assert!(
            validate_base_url_with_class("http://localhost:7000", TrustClass::ConfirmedLocal)
                .is_ok()
        );
        assert!(
            validate_base_url_with_class("http://127.0.0.1:7000", TrustClass::ConfirmedLocal)
                .is_ok()
        );

        for bad in [
            "http://addon.example.org",            // plaintext remote
            "ftp://addon.example.org",             // wrong scheme
            "https://user:pass@addon.example.org", // embedded credentials
            "https://addon.example.org/?x=1",      // query
            "https://addon.example.org/#frag",     // fragment
            "not a url",
            "https://",
        ] {
            assert!(validate_base_url(bad).is_err(), "should reject {bad}");
        }

        // Manifest URL form normalizes to the base directory.
        let base = validate_base_url("https://addon.example.org/cfg/manifest.json").unwrap();
        assert_eq!(base.as_str(), "https://addon.example.org/cfg");
        assert_eq!(
            manifest_url(&base).as_str(),
            "https://addon.example.org/cfg/manifest.json"
        );
    }

    #[test]
    fn url_building_and_encoding() {
        let base = validate_base_url("https://addon.example.org/").unwrap();
        assert_eq!(
            manifest_url(&base).as_str(),
            "https://addon.example.org/manifest.json"
        );
        assert_eq!(
            catalog_url(&base, "movie", "top", &[]).as_str(),
            "https://addon.example.org/catalog/movie/top.json"
        );
        // Search values encode spaces and cannot inject extra args via & or =.
        assert_eq!(
            catalog_url(
                &base,
                "movie",
                "search",
                &[("search", "game of thrones & dragons=1"), ("skip", "100")]
            )
            .as_str(),
            "https://addon.example.org/catalog/movie/search/\
             search=game%20of%20thrones%20%26%20dragons%3D1&skip=100.json"
        );
        // Episode IDs keep their colons; slashes in IDs are encoded.
        assert_eq!(
            stream_url(&base, "series", "tt0108778:1:2").as_str(),
            "https://addon.example.org/stream/series/tt0108778:1:2.json"
        );
        assert_eq!(
            meta_url(&base, "movie", "a/b?c").as_str(),
            "https://addon.example.org/meta/movie/a%2Fb%3Fc.json"
        );
        assert_eq!(
            subtitles_url(&base, "movie", "tt123").as_str(),
            "https://addon.example.org/subtitles/movie/tt123.json"
        );
        assert_eq!(
            subtitles_url_with_extra(&base, "movie", "hash", &[("videoSize", "123")]).as_str(),
            "https://addon.example.org/subtitles/movie/hash/videoSize=123.json"
        );
    }

    #[test]
    fn stream_classification() {
        let playable: Stream =
            serde_json::from_str(r#"{"url":"https://cdn.example.org/movie.mkv","name":"HD"}"#)
                .unwrap();
        assert!(matches!(
            classify_stream(&playable),
            StreamClass::Playable(_)
        ));

        let external: Stream =
            serde_json::from_str(r#"{"externalUrl":"https://service.example.org/watch/1"}"#)
                .unwrap();
        assert!(matches!(
            classify_stream(&external),
            StreamClass::External(_)
        ));

        let torrent: Stream = serde_json::from_str(r#"{"infoHash":"abc123","fileIdx":2}"#).unwrap();
        assert_eq!(
            classify_stream(&torrent),
            StreamClass::Unsupported(UnsupportedReason::Torrent)
        );

        let yt: Stream = serde_json::from_str(r#"{"ytId":"dQw4w9WgXcQ"}"#).unwrap();
        assert_eq!(
            classify_stream(&yt),
            StreamClass::Unsupported(UnsupportedReason::YouTube)
        );

        let empty = Stream::default();
        assert_eq!(
            classify_stream(&empty),
            StreamClass::Unsupported(UnsupportedReason::MissingSource)
        );

        let ftp: Stream = serde_json::from_str(r#"{"url":"ftp://example.org/m.mkv"}"#).unwrap();
        assert!(matches!(
            classify_stream(&ftp),
            StreamClass::Unsupported(UnsupportedReason::UnsupportedScheme(_))
        ));

        let junk: Stream = serde_json::from_str(r#"{"url":"::not a url"}"#).unwrap();
        assert!(matches!(
            classify_stream(&junk),
            StreamClass::Unsupported(UnsupportedReason::InvalidUrl(_))
        ));
    }

    #[test]
    fn meta_with_videos_and_flexible_numbers() {
        let json = r#"{
            "meta": {
                "id": "tt0108778", "type": "series", "name": "Example Show",
                "poster": "https://example.org/p.jpg", "posterShape": "poster",
                "releaseInfo": 1994, "imdbRating": 8.9,
                "genres": ["Comedy"],
                "videos": [
                    {"id": "tt0108778:1:1", "title": "Pilot", "season": 1,
                     "episode": 1, "released": "1994-09-22T00:00:00.000Z"},
                    {"id": "tt0108778:1:2", "title": "Second", "season": 1, "episode": 2}
                ],
                "unknownField": 42
            },
            "cacheMaxAge": 3600
        }"#;
        let resp: MetaResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.meta.release_info.as_deref(), Some("1994"));
        assert_eq!(resp.meta.imdb_rating.as_deref(), Some("8.9"));
        assert_eq!(resp.meta.videos.len(), 2);
        assert_eq!(resp.meta.videos[0].season, Some(1));
        assert_eq!(resp.cache.cache_max_age, Some(3600));
        assert_eq!(resp.meta.preview().name, "Example Show");

        // String forms still parse identically.
        let preview: MetaPreview = serde_json::from_str(
            r#"{"id":"tt1","type":"movie","name":"M","releaseInfo":"2000-2014",
                "imdbRating":"7.5"}"#,
        )
        .unwrap();
        assert_eq!(preview.release_info.as_deref(), Some("2000-2014"));
        assert_eq!(preview.imdb_rating.as_deref(), Some("7.5"));
    }

    #[test]
    fn response_wrappers_parse() {
        let catalog: CatalogResponse =
            serde_json::from_str(r#"{"metas":[{"id":"tt1","type":"movie","name":"M"}]}"#).unwrap();
        assert_eq!(catalog.metas.len(), 1);

        let streams: StreamResponse = serde_json::from_str(
            r#"{"streams":[{"url":"https://x.example/m.mkv",
                "behaviorHints":{"bingeGroup":"g1","notWebReady":true,
                "filename":"m.mkv","proxyHeaders":{"request":{"Referer":"https://x.example"}}}}]}"#,
        )
        .unwrap();
        let hints = &streams.streams[0].behavior_hints;
        assert_eq!(hints.binge_group.as_deref(), Some("g1"));
        assert!(hints.not_web_ready);
        assert!(hints.proxy_headers.is_some());

        let subs: SubtitlesResponse = serde_json::from_str(
            r#"{"subtitles":[{"id":"1","url":"https://x.example/en.srt","lang":"eng","label":"English"}]}"#,
        )
        .unwrap();
        assert_eq!(subs.subtitles[0].lang, "eng");
    }

    #[test]
    fn client_builds_with_limits() {
        build_client().expect("client builds");
        assert_eq!(MAX_RESPONSE_BYTES, 4 * 1024 * 1024);
        assert_eq!(REQUEST_TIMEOUT.as_secs(), 15);
    }
    #[test]
    fn manifest_validate_caps_counts_lengths_and_control_chars() {
        // Thousands of catalogs/resources/types and huge/control-char
        // identifiers must not validate (fan-out planning bound).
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
        assert!(matches!(
            m.validate(),
            Err(AddonError::InvalidManifestField { .. })
        ));
        // Each dimension alone trips the cap.
        let mut m = manifest();
        m.name = "x\u{202e}evil".into();
        assert!(m.validate().is_err(), "bidi override in name");
        let mut m = manifest();
        m.catalogs = (0..300)
            .map(|i| CatalogDef {
                kind: "movie".into(),
                id: format!("c{i}"),
                name: String::new(),
                extra: Vec::new(),
            })
            .collect();
        assert!(m.validate().is_err(), "catalog count cap");
        let mut m = manifest();
        m.types = vec!["movie".into(); 100];
        assert!(m.validate().is_err(), "type count cap");
    }

    #[test]
    fn catalog_dot_segments_cannot_escape_namespace() {
        let base = validate_base_url_with_class(
            "http://127.0.0.1:7000/SECRETTOKEN",
            TrustClass::ConfirmedLocal,
        )
        .unwrap();
        assert_eq!(
            catalog_url(&base, "..", "top", &[]).path(),
            "/SECRETTOKEN/catalog/_dotdot_/top.json"
        );
        assert_eq!(
            catalog_url(&base, ".", "top", &[]).path(),
            "/SECRETTOKEN/catalog/_dot_/top.json"
        );
        // Id stands alone when extras follow: encoded too. Without
        // extras `.json` makes it a non-dot segment, spelling kept.
        assert_eq!(
            catalog_url(&base, "movie", "..", &[("skip", "100")]).path(),
            "/SECRETTOKEN/catalog/movie/_dotdot_/skip=100.json"
        );
        assert_eq!(
            meta_url(&base, "movie", "..").path(),
            "/SECRETTOKEN/meta/movie/...json"
        );
        // And a manifest declaring such a catalog/type is refused.
        let m: Manifest = serde_json::from_str(
            r#"{"id":"x","version":"1","name":"X","resources":["catalog"],
                "types":[".."],"catalogs":[{"type":"..","id":"top"}]}"#,
        )
        .unwrap();
        assert!(m.validate().is_err());
    }
}
