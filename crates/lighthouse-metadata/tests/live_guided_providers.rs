//! Live verification of the guided first-launch providers
//! (registry/default-addons.json) through Cinema's real client
//! paths: `registry::enable_guided` (manifest fetch/validate/
//! install), a targeted `catalogs` browse, `search`, and
//! `details` (meta) for the first catalog entry.
//!
//! **Network test — never runs by default.** It is `#[ignore]`d
//! and additionally refuses to run unless
//! `CINEMA_LIVE_GUIDED_PROVIDERS=1` is set, so an accidental
//! `--ignored` sweep cannot hammer third-party endpoints.
//! Run deliberately, one provider at a time is not possible by
//! design: providers are exercised sequentially with a pause
//! between them, one browse catalog + one search + one meta
//! each (search fans out only to that provider's own declared
//! search catalogs, because each provider gets a fresh
//! in-memory database). No credentials, no stream/subtitle
//! requests, read-only GETs only.
//!
//! ```text
//! CINEMA_LIVE_GUIDED_PROVIDERS=1 cargo test -p lighthouse-metadata \
//!   --test live_guided_providers -- --ignored --nocapture
//! ```
//!
//! Expectations are derived from each registry entry's declared
//! `provides`: a catalog-only provider must browse but its
//! search must query nothing and its meta must be refused
//! locally (no fetch); catalog+meta(+search) providers must
//! return non-empty browse/search rows and a parseable meta.
//! Evidence from runs of this harness is recorded in
//! `docs/audit/evidence/firstlaunch-real-providers.md`.

use std::time::{Duration, Instant};

use lighthouse_db::Database;
use lighthouse_metadata::registry::{enable_guided, DefaultRegistry};
use lighthouse_metadata::{CatalogKey, CatalogQuery, MetadataService};

/// Per-provider live probe parameters. The browse catalog and
/// search term are the smallest representative slice of what
/// first launch would show; they are not product defaults.
struct Probe {
    registry_id: &'static str,
    browse_kind: &'static str,
    browse_catalog: &'static str,
    search_term: &'static str,
}

const PROBES: &[Probe] = &[
    // TMDB probe choices are the catalog/search that answered
    // live on 2026-12-28: `tmdb.top`/`latest`/`year`/`language`
    // answered 404 (upstream Redis retries) and `search=matrix`
    // answered 504 twice, while trending and `search=dune`
    // answered 200. The harness verifies the client paths
    // against a working slice; upstream breakage of the other
    // catalogs is evidence, recorded in the doc above — a
    // future run failing here may be the provider, not Cinema.
    Probe {
        registry_id: "tmdb-addon",
        browse_kind: "movie",
        browse_catalog: "tmdb.trending",
        search_term: "dune",
    },
    Probe {
        registry_id: "pw.ers.netflix-catalog",
        browse_kind: "movie",
        browse_catalog: "nfx",
        search_term: "matrix",
    },
    Probe {
        registry_id: "community.anime.kitsu",
        browse_kind: "anime",
        browse_catalog: "kitsu-anime-trending",
        search_term: "naruto",
    },
];

#[tokio::test]
#[ignore = "live network: guided providers; set CINEMA_LIVE_GUIDED_PROVIDERS=1"]
async fn guided_providers_respond_and_parse_through_client() {
    assert_eq!(
        std::env::var("CINEMA_LIVE_GUIDED_PROVIDERS").as_deref(),
        Ok("1"),
        "refusing live run: set CINEMA_LIVE_GUIDED_PROVIDERS=1 to opt in"
    );
    let registry = DefaultRegistry::embedded().expect("embedded registry parses");
    // The harness covers exactly the guided entries, no more:
    // a new guided provider must get a probe (and evidence)
    // before it can ship in the registry unnoticed.
    // The subtitle service has no catalog to probe here.
    let guided_ids: Vec<&str> = registry
        .guided()
        .filter(|e| e.provides.iter().any(|what| what == "catalog"))
        .map(|e| e.id.as_str())
        .collect();
    let probe_ids: Vec<&str> = PROBES.iter().map(|p| p.registry_id).collect();
    assert_eq!(
        guided_ids, probe_ids,
        "guided registry entries and live probes diverged"
    );

    for (index, probe) in PROBES.iter().enumerate() {
        if index > 0 {
            // Be a polite client of small community endpoints.
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        let entry = registry
            .guided()
            .find(|e| e.id == probe.registry_id)
            .expect("probe id is a guided entry");
        let provides = |what: &str| entry.provides.iter().any(|p| p == what);
        println!(
            "== {} ({}) provides={:?}",
            entry.id, entry.name, entry.provides
        );

        let svc = MetadataService::new(Database::open_in_memory().unwrap()).unwrap();

        // Manifest: the guided one-tap install path itself.
        let started = Instant::now();
        let info = enable_guided(&svc, entry)
            .await
            .unwrap_or_else(|e| panic!("{}: guided install failed: {e}", entry.id));
        println!(
            "manifest: ok id={} version={} enabled={} in {:?}",
            info.id(),
            info.version(),
            info.enabled(),
            started.elapsed()
        );
        assert_eq!(info.id(), entry.id, "manifest id != registry id");
        assert!(info.enabled(), "guided install must start enabled");

        // Browse: exactly one declared catalog, targeted.
        let started = Instant::now();
        let page = svc
            .catalogs(&CatalogQuery::browse().only_catalog(CatalogKey {
                addon_id: entry.id.clone(),
                catalog_kind: probe.browse_kind.to_owned(),
                catalog_id: probe.browse_catalog.to_owned(),
            }))
            .await
            .unwrap_or_else(|e| panic!("{}: catalogs failed: {e}", entry.id));
        assert_eq!(page.rows.len(), 1, "{}: expected one browse row", entry.id);
        let row = &page.rows[0];
        println!(
            "catalog {}/{}: entries={} error={:?} from_cache={} next_skip={:?} in {:?}",
            row.catalog_kind,
            row.catalog_id,
            row.entries.len(),
            row.error,
            row.from_cache,
            row.next_skip,
            started.elapsed()
        );
        assert!(row.error.is_none(), "{}: browse row error", entry.id);
        assert!(
            !row.entries.is_empty(),
            "{}: browse catalog returned no parseable entries",
            entry.id
        );
        let first = row.entries[0].clone();
        println!(
            "  first entry: addon_kind={} external_id={} kind={} year={:?} genres={} poster={}",
            first.addon_kind,
            first.external_id,
            first.item.kind.as_str(),
            first.item.year,
            first.item.genres.len(),
            first.item.poster_url.is_some()
        );

        // Search: only catalogs declaring the search extra are
        // queried; a catalog-only provider must query nothing.
        let started = Instant::now();
        let results = svc
            .search(probe.search_term, None)
            .await
            .unwrap_or_else(|e| panic!("{}: search failed: {e}", entry.id));
        println!(
            "search {:?}: entries={} errors={:?} in {:?}",
            probe.search_term,
            results.entries.len(),
            results
                .errors
                .iter()
                .map(|e| format!("{}/{}: {}", e.catalog_kind, e.catalog_id, e.message))
                .collect::<Vec<_>>(),
            started.elapsed()
        );
        if provides("search") || entry.id == "community.anime.kitsu" {
            // Kitsu's registry entry lists catalog+meta, but its
            // manifest declares a search-required catalog, so
            // search must work through the catalog resource.
            assert!(
                !results.entries.is_empty(),
                "{}: search returned no entries",
                entry.id
            );
            // Attributed per-catalog errors beside landed
            // entries are partial search, not a client failure
            // (live 2026-12-28: TMDB series search 504 while
            // movie search answered). They are printed above
            // for the evidence record.
            if !results.errors.is_empty() {
                println!("  note: partial search (see errors above)");
            }
        } else {
            assert!(
                results.entries.is_empty() && results.errors.is_empty(),
                "{}: no search catalog declared, so search must query nothing",
                entry.id
            );
        }

        // Meta: details for the first browse entry, from the
        // provider that produced it.
        let started = Instant::now();
        match svc.details(&first).await {
            Ok(detail) => {
                println!(
                    "meta {}: ok kind={} episodes={} seasons={} from_cache={} play_target={:?} in {:?}",
                    first.external_id,
                    detail.details.item.kind.as_str(),
                    detail.details.episodes.len(),
                    detail.seasons.len(),
                    detail.from_cache,
                    detail.play_target_id(),
                    started.elapsed()
                );
                assert!(
                    provides("meta"),
                    "{}: meta answered but registry does not declare it",
                    entry.id
                );
                assert_eq!(detail.external_id, first.external_id);
            }
            Err(e) => {
                println!(
                    "meta {}: refused/failed in {:?}: {e}",
                    first.external_id,
                    started.elapsed()
                );
                assert!(
                    !provides("meta"),
                    "{}: meta declared in registry but details failed: {e}",
                    entry.id
                );
            }
        }
    }
}
