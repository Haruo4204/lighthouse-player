//! Reproducible performance benchmarks (Workstream F).
//! Run: cargo test --release -p lighthouse-db --test perf_bench -- --ignored --nocapture
use std::time::Instant;

use lighthouse_core::{Episode, MediaId, MediaItem, MediaKind, Profile, Season, WatchProgress};
use lighthouse_db::Database;

const NOW: i64 = 1_700_000_000;
const N: usize = 10_000;

fn seeded() -> (Database, Profile) {
    let db = Database::open_in_memory().unwrap();
    let profile = Profile::new("Bench");
    db.create_profile(&profile, NOW).unwrap();
    for i in 0..N {
        let mut item = MediaItem::new(
            MediaId::imdb(format!("tt{i:07}")).unwrap(),
            MediaKind::Movie,
            format!("Movie {i}"),
        );
        item.year = Some(1990 + (i % 35) as u16);
        item.genres = vec!["Drama".into()];
        item.rating = Some(7.5);
        db.upsert_media_item(&item, NOW).unwrap();
        db.save_playback_progress(
            profile.id,
            &item.id,
            None,
            WatchProgress::new(1800.0, 3600.0).unwrap(),
            NOW + i as i64,
        )
        .unwrap();
        if i % 10 == 0 {
            db.add_favorite(profile.id, &item.id, NOW + i as i64)
                .unwrap();
        }
    }
    (db, profile)
}

fn bench<F: FnMut() -> usize>(name: &str, iters: u32, mut f: F) {
    let mut times = Vec::new();
    let mut sink = 0usize;
    for _ in 0..iters {
        let t = Instant::now();
        sink += f();
        times.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p50 = times[times.len() / 2];
    let p95 = times[(times.len() as f64 * 0.95) as usize];
    println!("{name}: p50={p50:.3}ms p95={p95:.3}ms iters={iters} sink={sink}");
}

#[test]
#[ignore = "benchmark; run with --ignored --nocapture in release"]
fn perf_bench_db_10k() {
    let t = Instant::now();
    let (db, profile) = seeded();
    println!(
        "seed {N} items+progress+1k favorites: {:.1}ms",
        t.elapsed().as_secs_f64() * 1000.0
    );

    bench("continue_watching(50) @10k", 200, || {
        db.continue_watching(profile.id, 50).unwrap().len()
    });
    bench("list_favorites(1k)", 50, || {
        db.list_favorites(profile.id).unwrap().len()
    });
    bench(
        "list_all_playback_progress @10k (unbounded, avoid on UI)",
        20,
        || db.list_all_playback_progress(profile.id).unwrap().len(),
    );
    bench("list_playback_progress_page(50) first @10k", 200, || {
        db.list_playback_progress_page(profile.id, 50, None)
            .unwrap()
            .entries
            .len()
    });
    // Deep page: cursor near the end of the 10k set.
    let mut cursor = None;
    for _ in 0..99 {
        let page = db
            .list_playback_progress_page(profile.id, 100, cursor.as_ref())
            .unwrap();
        cursor = page.next_cursor;
    }
    bench("list_playback_progress_page(50) deep @10k", 200, || {
        db.list_playback_progress_page(profile.id, 50, cursor.as_ref())
            .unwrap()
            .entries
            .len()
    });
    bench("count_playback_progress @10k", 200, || {
        db.count_playback_progress(profile.id).unwrap()
    });
    let id = MediaId::imdb("tt0005000").unwrap();
    bench("get_media_item point", 1000, || {
        db.get_media_item(&id).unwrap().map(|_| 1).unwrap_or(0)
    });
    bench("get_playback_progress point", 1000, || {
        db.get_playback_progress(profile.id, &id, None)
            .unwrap()
            .map(|_| 1)
            .unwrap_or(0)
    });

    // Startup proxy: open + migrate in-memory, and file-backed reopen.
    bench("open_in_memory+migrate", 50, || {
        let d = Database::open_in_memory().unwrap();
        d.schema_version().unwrap() as usize
    });
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("chc-perf-bench");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bench.db");
    let _ = std::fs::remove_file(&path);
    {
        let d = Database::open(&path).unwrap();
        drop(d);
    }
    bench("open file+migration-check (warm)", 50, || {
        let d = Database::open(&path).unwrap();
        d.schema_version().unwrap() as usize
    });
    let _ = std::fs::remove_file(&path);

    // Bulk details upsert: 1 item + 10 seasons + 500 episodes in
    // one transaction vs the old per-episode transaction loop.
    let series_id = MediaId::imdb("tt9000000").unwrap();
    let series = MediaItem::new(series_id.clone(), MediaKind::Series, "Bench Show");
    let seasons: Vec<Season> = (1..=10)
        .map(|n| Season::new(series_id.clone(), n))
        .collect();
    let episodes: Vec<Episode> = (1..=10)
        .flat_map(|season| {
            (1..=50).map(move |ep| {
                Episode::new(
                    MediaId::imdb("tt9000000").unwrap(),
                    season,
                    ep,
                    format!("S{season}E{ep}"),
                )
            })
        })
        .collect();
    bench("upsert_media_details 500 eps single-tx", 20, || {
        db.upsert_media_details(&series_id, &series, &seasons, &episodes, NOW)
            .unwrap();
        episodes.len()
    });
    bench(
        "per-episode upsert loop 500 eps (old details path)",
        5,
        || {
            for episode in &episodes {
                db.upsert_episode(episode).unwrap();
            }
            episodes.len()
        },
    );

    // Backup of the 10k-row database (online backup + verify).
    let backup_path = dir.join("bench-backup.db");
    bench("backup_to @10k rows", 10, || {
        db.backup_to(&backup_path).unwrap();
        1
    });
    let _ = std::fs::remove_file(&backup_path);
}
