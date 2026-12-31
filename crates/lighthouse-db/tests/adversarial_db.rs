//! Adversarial QA (Workstream G): corrupted/locked/truncated DB,
//! FK violations, invalid stored rows, WAL/partial-write recovery,
//! 10k-row libraries, invalid settings values. Temp dirs only.
//! `bug_*` tests assert current bad behavior so the suite stays green.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use lighthouse_core::{MediaId, MediaItem, MediaKind, Profile, WatchProgress};
use lighthouse_db::{Database, DbError, Download, DownloadStatus, InstalledExtension};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "cinema-adversarial-db-{tag}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn movie(id: &str) -> MediaItem {
    MediaItem::new(
        MediaId::imdb(id).unwrap(),
        MediaKind::Movie,
        format!("Film {id}"),
    )
}

fn seeded() -> (Database, Profile) {
    let db = Database::open_in_memory().unwrap();
    let profile = Profile::new("Alex");
    db.create_profile(&profile, 1_700_000_000).unwrap();
    db.upsert_media_item(&movie("tt0000001"), 1_700_000_000)
        .unwrap();
    (db, profile)
}

#[test]
fn garbage_and_truncated_files_are_rejected_not_panicked() {
    let dir = temp_dir("garbage");
    let garbage = dir.join("garbage.db");
    std::fs::write(
        &garbage,
        b"this is not sqlite at all, just text padding........",
    )
    .unwrap();
    assert!(Database::open(&garbage).is_err());

    let good = dir.join("good.db");
    {
        let db = Database::open(&good).unwrap();
        db.create_profile(&Profile::new("Alex"), 1).unwrap();
    }
    let bytes = std::fs::read(&good).unwrap();
    for cut in [16, 100, bytes.len() / 2] {
        let truncated = dir.join(format!("trunc-{cut}.db"));
        std::fs::write(&truncated, &bytes[..cut]).unwrap();
        // Either a clean error or (header-only cuts) an empty-but-valid
        // DB; never a panic, never silently half the data.
        if let Ok(db) = Database::open(&truncated) {
            let _ = db.list_profiles();
        }
    }
    // A directory where the file should be, and a file as parent dir.
    assert!(Database::open(&dir).is_err());
    assert!(Database::open(good.join("child.db")).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn wrong_schema_version_with_missing_tables_rejected_at_open() {
    // FIXED (W1b): open() verifies expected tables for the schema
    // version; a DB claiming current version with tables dropped
    // (corruption, partial restore, tampering) fails at open with
    // InvalidData instead of later "no such table" errors.
    let dir = temp_dir("schema");
    let path = dir.join("empty-v4.db");
    {
        let db = Database::open(&path).unwrap();
        db.connection()
            .execute_batch(
                "PRAGMA foreign_keys=OFF;
                 DROP TABLE profiles; DROP TABLE media_items;",
            )
            .unwrap();
    }
    assert!(matches!(
        Database::open(&path),
        Err(DbError::InvalidData(_))
    ));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn negative_and_future_schema_versions() {
    let dir = temp_dir("versions");
    for version in [-1_i64, 999] {
        let path = dir.join(format!("v{version}.db"));
        {
            let db = Database::open(&path).unwrap();
            db.connection()
                .execute_batch(&format!("PRAGMA user_version = {version}"))
                .unwrap();
        }
        let result = Database::open(&path);
        if version > 4 {
            assert!(matches!(
                result,
                Err(DbError::UnsupportedSchemaVersion { found: 999, .. })
            ));
        } else {
            // Negative: treated as "needs migration"; CREATE TABLE on
            // existing tables errors rather than a typed rejection.
            assert!(result.is_err());
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn fk_violations_error_without_partial_writes() {
    let (db, profile) = seeded();
    let ghost = Profile::new("Ghost");
    let id = MediaId::imdb("tt0000001").unwrap();
    assert!(db.add_favorite(ghost.id, &id, 1).is_err());
    assert!(db
        .add_favorite(profile.id, &MediaId::imdb("tt9999999").unwrap(), 1)
        .is_err());
    assert!(db.list_favorites(profile.id).unwrap().is_empty());
    assert!(db
        .save_playback_progress(
            ghost.id,
            &id,
            None,
            WatchProgress::new(10.0, 100.0).unwrap(),
            1
        )
        .is_err());
    assert!(db
        .set_extension_setting("not-installed", "k", &serde_json::json!(1), 1)
        .is_err());
    // Collection with a nonexistent member: whole create rolls back.
    let mut coll = lighthouse_core::Collection::new(profile.id, "C");
    coll.item_ids = vec![id.clone(), MediaId::imdb("tt9999999").unwrap()];
    assert!(db.create_collection(&coll, 1).is_err());
    assert!(db.list_collections(profile.id).unwrap().is_empty());
}

#[test]
fn locked_database_errors_then_recovers() {
    let dir = temp_dir("locked");
    let path = dir.join("locked.db");
    let writer = Database::open(&path).unwrap();
    let profile = Profile::new("Alex");
    writer.create_profile(&profile, 1).unwrap();
    let contender = Database::open(&path).unwrap();
    // Shorten the contender's busy timeout so the test stays fast;
    // production default is 5 s (same error, slower).
    contender
        .connection()
        .execute_batch("PRAGMA busy_timeout = 50")
        .unwrap();
    writer
        .connection()
        .execute_batch("BEGIN EXCLUSIVE; UPDATE profiles SET name='Held'")
        .unwrap();
    let blocked = contender.create_profile(&Profile::new("Other"), 2);
    assert!(blocked.is_err(), "locked DB must error, not hang/corrupt");
    writer.connection().execute_batch("ROLLBACK").unwrap();
    contender.create_profile(&Profile::new("Other"), 2).unwrap();
    assert_eq!(contender.list_profiles().unwrap().len(), 2);
    let _ = std::fs::remove_dir_all(&dir); // Windows keeps open databases
}

#[test]
fn uncommitted_transaction_rolls_back_on_drop_wal_reopens() {
    // Unexpected-shutdown simulation: a connection dropped mid-
    // transaction (no commit) must leave no partial write; committed
    // WAL data survives reopen without a checkpoint.
    let dir = temp_dir("wal");
    let path = dir.join("wal.db");
    {
        let db = Database::open(&path).unwrap();
        db.create_profile(&Profile::new("Committed"), 1).unwrap();
        db.connection()
            .execute_batch(
                "BEGIN; INSERT INTO profiles VALUES
                 ('11111111-1111-4111-8111-111111111111','Partial',NULL,1,1)",
            )
            .unwrap();
        // drop with transaction open == crash before commit
    }
    let db = Database::open(&path).unwrap();
    let names: Vec<String> = db
        .list_profiles()
        .unwrap()
        .into_iter()
        .map(|p| p.name)
        .collect();
    assert_eq!(names, ["Committed"]);
    let _ = std::fs::remove_dir_all(&dir); // Windows keeps open databases
}

#[test]
fn bug_invalid_stored_rows_returned_unvalidated() {
    // BUG (medium, streaming/db): row mappers construct domain types
    // literally without validate(). Corrupt/tampered rows (bad year,
    // rating, poster, empty title, negative progress) flow to callers
    // as if valid. Only kind/uuid/genres-JSON shape are checked.
    let (db, profile) = seeded();
    db.connection()
        .execute_batch(
            "UPDATE media_items SET title='', year=1200, rating=99.0,
             poster_url='file:///etc/passwd', genres_json='[\"\",\"\"]';
             INSERT INTO playback_progress VALUES
             ((SELECT id FROM profiles),'imdb','tt0000001','',NULL,NULL,-50,100,1)",
        )
        .unwrap();
    let item = db
        .get_media_item(&MediaId::imdb("tt0000001").unwrap())
        .unwrap()
        .unwrap();
    assert!(item.validate().is_err(), "returned item is invalid");
    assert_eq!(item.year, Some(1200));
    // W1b: corrupt progress fails typed instead of flowing out.
    assert!(matches!(
        db.get_playback_progress(profile.id, &item.id, None),
        Err(DbError::InvalidData(_))
    ));
}

#[test]
fn one_corrupt_row_no_longer_poisons_whole_list() {
    // FIXED (W1b): corrupt-row isolation — bad genres_json
    // degrades to no genres, the item and list survive.
    let (db, profile) = seeded();
    db.upsert_media_item(&movie("tt0000002"), 1).unwrap();
    db.add_favorite(profile.id, &MediaId::imdb("tt0000001").unwrap(), 1)
        .unwrap();
    db.add_favorite(profile.id, &MediaId::imdb("tt0000002").unwrap(), 2)
        .unwrap();
    db.connection()
        .execute_batch(
            "UPDATE media_items SET genres_json='not json' WHERE external_id='tt0000002'",
        )
        .unwrap();
    let favorites = db.list_favorites(profile.id).unwrap();
    assert_eq!(favorites.len(), 2);
    assert!(favorites
        .iter()
        .find(|item| item.id.external_id == "tt0000002")
        .unwrap()
        .genres
        .is_empty());
    // The good item is still reachable individually.
    assert!(db
        .get_media_item(&MediaId::imdb("tt0000001").unwrap())
        .unwrap()
        .is_some());
}

#[test]
fn settings_invalid_and_huge_values() {
    let (db, _profile) = seeded();
    // Empty key and multi-MB values are accepted verbatim (no caps).
    db.set_app_setting("", &serde_json::json!({"x": 1}), 1)
        .unwrap();
    let huge = serde_json::Value::String("x".repeat(5_000_000));
    db.set_app_setting("huge", &huge, 1).unwrap();
    assert_eq!(db.get_app_setting("huge").unwrap().unwrap(), huge);
    // Corrupt stored JSON errors (typed), missing key is None.
    db.connection()
        .execute_batch("INSERT INTO app_settings VALUES ('bad','{oops',1)")
        .unwrap();
    assert!(db.get_app_setting("bad").is_err());
    assert!(db.get_app_setting("missing").unwrap().is_none());
    // Wrong-typed values round-trip; interpretation is the caller's job.
    db.set_app_setting("volume", &serde_json::json!("loud"), 1)
        .unwrap();
    assert_eq!(db.get_app_setting("volume").unwrap().unwrap(), "loud");
}

#[test]
fn cache_bounds_and_corrupt_payload() {
    let (db, _p) = seeded();
    db.put_cached_metadata("k1", &serde_json::json!({"a": "x".repeat(1000)}), 100, 200)
        .unwrap();
    db.put_cached_metadata("k2", &serde_json::json!({"b": 1}), 100, 50)
        .unwrap(); // already expired
    assert!(db.get_cached_metadata("k2", 100).unwrap().is_none());
    assert!(db.get_cached_metadata("k1", 150).unwrap().is_some());
    // Corrupt payload: typed error at this layer (service treats as miss).
    db.connection()
        .execute_batch("INSERT INTO cached_metadata VALUES ('bad','{oops',100,9999)")
        .unwrap();
    assert!(db.get_cached_metadata("bad", 150).is_err());
    // Byte-limit purge incl. negative limit (documented as 0).
    let deleted = db.purge_cache_to_byte_limit(150, -5).unwrap();
    assert!(deleted >= 1);
    assert!(db.get_cached_metadata("k1", 150).unwrap().is_none());
}

#[test]
fn uninstall_like_escape_and_prefix_isolation() {
    let (db, _p) = seeded();
    // Addon ids containing LIKE wildcards must not purge other addons.
    for (key, _) in [
        ("catalog:v2|3:a%b|movie|top|-|-|0", ()),
        ("catalog:v2|3:axb|movie|top|-|-|0", ()),
        ("meta:v1|3:a_b|movie|tt1", ()),
        ("meta:v1|3:acb|movie|tt1", ()),
    ] {
        db.put_cached_metadata(key, &serde_json::json!({}), 100, 9999)
            .unwrap();
    }
    db.purge_extension_cache("a%b").unwrap();
    assert!(db
        .get_cached_metadata("catalog:v2|3:axb|movie|top|-|-|0", 200)
        .unwrap()
        .is_some());
    db.purge_extension_cache("a_b").unwrap();
    assert!(db
        .get_cached_metadata("meta:v1|3:acb|movie|tt1", 200)
        .unwrap()
        .is_some());
}

#[test]
fn bug_download_records_unvalidated_extension_records_validated() {
    // BUG (low, streaming/db): insert_download does no domain
    // validation: negative byte counts, downloaded > total, and
    // file:// source URLs all persist. install_extension used to
    // share the bug (empty id/name persisted); Team 14 fixed that
    // half — see extension_install_record_is_validated_at_db_boundary.
    let (db, profile) = seeded();
    let download = Download {
        id: Profile::new("id-source").id,
        profile_id: Some(profile.id),
        media_id: MediaId::imdb("tt0000001").unwrap(),
        source_url: "file:///etc/passwd".into(),
        local_path: Some("/etc/passwd".into()),
        status: DownloadStatus::Downloading,
        bytes_total: Some(-100),
        bytes_downloaded: -50,
        created_at: 1,
        updated_at: 1,
    };
    db.insert_download(&download).unwrap();
    assert!(db
        .update_download_progress(download.id, DownloadStatus::Completed, i64::MAX, Some(1), 2)
        .unwrap());
    let ext = InstalledExtension::new("", "", "", 1);
    assert!(db.install_extension(&ext).is_err());
    assert!(db.list_installed_extensions().unwrap().is_empty());
}

#[test]
fn progress_episode_zero_and_absurd_timestamps() {
    let (db, profile) = seeded();
    let id = MediaId::imdb("tt0000001").unwrap();
    // Episode (0,0) is accepted here although Episode::validate rejects
    // episode_number 0; it keys as s00e00, distinct from movie row ''.
    db.save_playback_progress(
        profile.id,
        &id,
        Some((0, 0)),
        WatchProgress::new(10.0, 100.0).unwrap(),
        i64::MIN,
    )
    .unwrap();
    assert!(db
        .get_playback_progress(profile.id, &id, Some((0, 0)))
        .unwrap()
        .is_some());
    assert!(db
        .get_playback_progress(profile.id, &id, None)
        .unwrap()
        .is_none());
    assert!(db
        .dismiss_continue_watching(profile.id, &id, None, f64::NAN, 1)
        .is_err());
    assert_eq!(db.continue_watching(profile.id, 0).unwrap().len(), 0);
}

#[test]
fn large_library_10k_items() {
    let (db, profile) = seeded();
    for i in 0..10_000 {
        let item = movie(&format!("tt{i:07}"));
        db.upsert_media_item(&item, 1_700_000_000 + i).unwrap();
        db.add_favorite(profile.id, &item.id, 1_700_000_000 + i)
            .unwrap();
        db.save_playback_progress(
            profile.id,
            &item.id,
            None,
            WatchProgress::new(600.0, 3600.0).unwrap(),
            1_700_000_000 + i,
        )
        .unwrap();
    }
    assert_eq!(db.list_favorites(profile.id).unwrap().len(), 10_000);
    assert_eq!(db.continue_watching(profile.id, 20).unwrap().len(), 20);
    assert_eq!(
        db.list_all_playback_progress(profile.id).unwrap().len(),
        10_000
    );
    // Duplicate favorite / progress writes stay idempotent at scale.
    let id = MediaId::imdb("tt0000001").unwrap();
    assert!(!db.add_favorite(profile.id, &id, 9).unwrap());
}

#[test]
fn concurrent_writers_same_file() {
    // Two connections (WAL) writing interleaved: no corruption, both
    // commits visible. (Database itself is single-connection; sharing
    // is via Mutex in the service layer.)
    let dir = temp_dir("concurrent");
    let path = dir.join("c.db");
    let a = Database::open(&path).unwrap();
    let b = Database::open(&path).unwrap();
    for i in 0..100 {
        a.upsert_media_item(&movie(&format!("tta{i:05}")), i)
            .unwrap();
        b.upsert_media_item(&movie(&format!("ttb{i:05}")), i)
            .unwrap();
    }
    assert!(a
        .get_media_item(&MediaId::imdb("ttb00099").unwrap())
        .unwrap()
        .is_some());
    assert!(b
        .get_media_item(&MediaId::imdb("tta00099").unwrap())
        .unwrap()
        .is_some());
    let _ = std::fs::remove_dir_all(&dir); // Windows keeps open databases
}
