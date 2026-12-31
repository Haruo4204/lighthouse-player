//! "My List" reuse proof (worker C): the existing favorites backend in
//! `lighthouse-db` already provides everything a My List surface needs —
//! add / remove / is-favorite / list, newest-first ordering, dedupe,
//! per-profile isolation, and on-disk persistence — for movies and
//! series alike. These integration tests exercise only the public API
//! (`Database::{open, open_in_memory, close, create_profile,
//! upsert_media_item, add_favorite, remove_favorite, is_favorite,
//! list_favorites}`), the same calls a My List UI would make; no raw
//! SQL and no schema assumptions beyond documented behavior.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use lighthouse_core::{MediaId, MediaItem, MediaKind, Profile};
use lighthouse_db::Database;

/// Fixed clock base: every timestamp is caller-supplied, so ordering
/// assertions are deterministic.
const NOW: i64 = 1_700_000_000;

fn movie(external_id: &str, title: &str) -> MediaItem {
    let mut item = MediaItem::new(MediaId::imdb(external_id).unwrap(), MediaKind::Movie, title);
    item.year = Some(1999);
    item.genres = vec!["Sci-Fi".to_owned()];
    item.rating = Some(8.7);
    item.poster_url = Some("https://example.com/poster.jpg".to_owned());
    item
}

fn series(external_id: &str, title: &str) -> MediaItem {
    let mut item = MediaItem::new(
        MediaId::imdb(external_id).unwrap(),
        MediaKind::Series,
        title,
    );
    item.year = Some(2008);
    item.genres = vec!["Drama".to_owned()];
    item.rating = Some(9.5);
    item.poster_url = Some("https://example.com/series-poster.jpg".to_owned());
    item
}

/// In-memory DB with one created profile, ready for upserts/favorites.
fn setup() -> (Database, Profile) {
    let db = Database::open_in_memory().unwrap();
    let profile = Profile::new("Alex");
    db.create_profile(&profile, NOW).unwrap();
    (db, profile)
}

fn upsert_all(db: &Database, items: &[MediaItem]) {
    for item in items {
        db.upsert_media_item(item, NOW).unwrap();
    }
}

fn titles(items: &[MediaItem]) -> Vec<&str> {
    items.iter().map(|item| item.title.as_str()).collect()
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "cinema-my-list-{tag}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn add_is_list_remove_movie_and_series() {
    let (db, profile) = setup();
    let film = movie("tt0133093", "The Matrix");
    let show = series("tt0903747", "Breaking Bad");
    upsert_all(&db, &[film.clone(), show.clone()]);

    // Empty My List, and nothing is a favorite yet.
    assert!(db.list_favorites(profile.id).unwrap().is_empty());
    assert!(!db.is_favorite(profile.id, &film.id).unwrap());
    assert!(!db.is_favorite(profile.id, &show.id).unwrap());

    // Add one movie and one series; both report "newly added".
    assert!(db.add_favorite(profile.id, &film.id, NOW).unwrap());
    assert!(db.add_favorite(profile.id, &show.id, NOW + 10).unwrap());
    assert!(db.is_favorite(profile.id, &film.id).unwrap());
    assert!(db.is_favorite(profile.id, &show.id).unwrap());

    // List returns full media items (kind + display metadata intact),
    // newest first: the series was added later.
    let list = db.list_favorites(profile.id).unwrap();
    assert_eq!(list, vec![show.clone(), film.clone()]);
    assert_eq!(list[0].kind, MediaKind::Series);
    assert_eq!(list[1].kind, MediaKind::Movie);

    // Remove the movie: reports removal once, then a no-op `false`,
    // and the series is untouched.
    assert!(db.remove_favorite(profile.id, &film.id).unwrap());
    assert!(!db.remove_favorite(profile.id, &film.id).unwrap());
    assert!(!db.is_favorite(profile.id, &film.id).unwrap());
    assert!(db.is_favorite(profile.id, &show.id).unwrap());
    assert_eq!(db.list_favorites(profile.id).unwrap(), vec![show]);
}

#[test]
fn list_is_newest_first_by_added_at_not_insertion_order() {
    let (db, profile) = setup();
    let oldest = movie("tt0000001", "Oldest");
    let middle = series("tt0000002", "Middle");
    let newest = movie("tt0000003", "Newest");
    upsert_all(&db, &[oldest.clone(), middle.clone(), newest.clone()]);

    // Insert deliberately out of timestamp order: ordering must follow
    // `added_at`, not the order rows happened to be written.
    assert!(db.add_favorite(profile.id, &newest.id, NOW + 300).unwrap());
    assert!(db.add_favorite(profile.id, &oldest.id, NOW + 100).unwrap());
    assert!(db.add_favorite(profile.id, &middle.id, NOW + 200).unwrap());

    assert_eq!(
        titles(&db.list_favorites(profile.id).unwrap()),
        vec!["Newest", "Middle", "Oldest"]
    );
}

#[test]
fn same_second_ties_break_deterministically_by_media_identity() {
    let (db, profile) = setup();
    // Same `added_at` for all three, inserted in reverse identity
    // order. Documented tie-break is (provider, external_id), so the
    // list is stable across calls/reopens instead of flickering.
    let a = movie("tt0000001", "Alpha");
    let b = series("tt0000002", "Beta");
    let c = movie("tt0000003", "Gamma");
    upsert_all(&db, &[a.clone(), b.clone(), c.clone()]);

    for item in [&c, &b, &a] {
        assert!(db.add_favorite(profile.id, &item.id, NOW).unwrap());
    }

    let first = db.list_favorites(profile.id).unwrap();
    assert_eq!(titles(&first), vec!["Alpha", "Beta", "Gamma"]);
    assert_eq!(db.list_favorites(profile.id).unwrap(), first);
}

#[test]
fn duplicate_add_is_idempotent_and_does_not_bump_ordering() {
    let (db, profile) = setup();
    let first = movie("tt0133093", "The Matrix");
    let second = series("tt0903747", "Breaking Bad");
    upsert_all(&db, &[first.clone(), second.clone()]);

    assert!(db.add_favorite(profile.id, &first.id, NOW).unwrap());
    assert!(db.add_favorite(profile.id, &second.id, NOW + 10).unwrap());

    // Re-adding (double-tap / retry / re-sync) is not an error, reports
    // `false`, creates no duplicate row, and — critically for My List
    // ordering — does not refresh `added_at`: even a far-future retry
    // timestamp leaves the original order untouched.
    assert!(!db
        .add_favorite(profile.id, &first.id, NOW + 999_999)
        .unwrap());
    assert!(!db
        .add_favorite(profile.id, &second.id, NOW + 999_999)
        .unwrap());

    let list = db.list_favorites(profile.id).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(titles(&list), vec!["Breaking Bad", "The Matrix"]);
}

#[test]
fn remove_then_readd_counts_as_new_and_becomes_newest() {
    let (db, profile) = setup();
    let film = movie("tt0133093", "The Matrix");
    let show = series("tt0903747", "Breaking Bad");
    upsert_all(&db, &[film.clone(), show.clone()]);

    assert!(db.add_favorite(profile.id, &film.id, NOW).unwrap());
    assert!(db.add_favorite(profile.id, &show.id, NOW + 10).unwrap());
    assert_eq!(
        titles(&db.list_favorites(profile.id).unwrap()),
        vec!["Breaking Bad", "The Matrix"]
    );

    // Unlike a duplicate add, an explicit remove + re-add is a fresh
    // entry: `true` again, and it moves to the front of My List.
    assert!(db.remove_favorite(profile.id, &film.id).unwrap());
    assert!(db.add_favorite(profile.id, &film.id, NOW + 20).unwrap());
    assert_eq!(
        titles(&db.list_favorites(profile.id).unwrap()),
        vec!["The Matrix", "Breaking Bad"]
    );
}

#[test]
fn favorites_are_isolated_per_profile() {
    let (db, alice) = setup();
    let bob = Profile::new("Bob");
    db.create_profile(&bob, NOW).unwrap();

    let film = movie("tt0133093", "The Matrix");
    let show = series("tt0903747", "Breaking Bad");
    upsert_all(&db, &[film.clone(), show.clone()]);

    // Both profiles can favorite the same item independently (the
    // dedupe key includes the profile), plus one private pick each.
    assert!(db.add_favorite(alice.id, &film.id, NOW).unwrap());
    assert!(db.add_favorite(bob.id, &film.id, NOW + 50).unwrap());
    assert!(db.add_favorite(alice.id, &show.id, NOW + 10).unwrap());

    assert!(db.is_favorite(alice.id, &film.id).unwrap());
    assert!(db.is_favorite(bob.id, &film.id).unwrap());
    assert!(db.is_favorite(alice.id, &show.id).unwrap());
    assert!(!db.is_favorite(bob.id, &show.id).unwrap());
    assert_eq!(
        titles(&db.list_favorites(alice.id).unwrap()),
        vec!["Breaking Bad", "The Matrix"]
    );
    assert_eq!(
        titles(&db.list_favorites(bob.id).unwrap()),
        vec!["The Matrix"]
    );

    // Removing from one profile never touches the other's list.
    assert!(db.remove_favorite(alice.id, &film.id).unwrap());
    assert!(!db.is_favorite(alice.id, &film.id).unwrap());
    assert!(db.is_favorite(bob.id, &film.id).unwrap());
    assert_eq!(
        titles(&db.list_favorites(bob.id).unwrap()),
        vec!["The Matrix"]
    );
}

#[test]
fn deleting_a_profile_removes_only_its_favorites() {
    let (db, alice) = setup();
    let bob = Profile::new("Bob");
    db.create_profile(&bob, NOW).unwrap();

    let film = movie("tt0133093", "The Matrix");
    upsert_all(&db, std::slice::from_ref(&film));
    assert!(db.add_favorite(alice.id, &film.id, NOW).unwrap());
    assert!(db.add_favorite(bob.id, &film.id, NOW).unwrap());

    assert!(db.delete_profile(alice.id).unwrap());
    assert!(db.list_favorites(alice.id).unwrap().is_empty());
    assert!(!db.is_favorite(alice.id, &film.id).unwrap());
    // Bob's My List and the shared media row survive.
    assert_eq!(
        titles(&db.list_favorites(bob.id).unwrap()),
        vec!["The Matrix"]
    );
}

#[test]
fn favorites_persist_across_close_and_reopen() {
    let dir = temp_dir("persist");
    let path = dir.join("cinema.db");
    let profile = Profile::new("Alex");
    let film = movie("tt0133093", "The Matrix");
    let show = series("tt0903747", "Breaking Bad");

    {
        let db = Database::open(&path).unwrap();
        db.create_profile(&profile, NOW).unwrap();
        upsert_all(&db, &[film.clone(), show.clone()]);
        assert!(db.add_favorite(profile.id, &film.id, NOW).unwrap());
        assert!(db.add_favorite(profile.id, &show.id, NOW + 10).unwrap());
        // Clean shutdown checkpoints the WAL, as on app exit.
        db.close().unwrap();
    }

    {
        // Reopen = next app launch: My List is intact, full items,
        // newest first, and `is_favorite` agrees.
        let db = Database::open(&path).unwrap();
        assert!(db.is_favorite(profile.id, &film.id).unwrap());
        assert!(db.is_favorite(profile.id, &show.id).unwrap());
        assert_eq!(
            db.list_favorites(profile.id).unwrap(),
            vec![show.clone(), film.clone()]
        );

        // A removal made in this session must persist too.
        assert!(db.remove_favorite(profile.id, &show.id).unwrap());
        db.close().unwrap();
    }

    {
        let db = Database::open(&path).unwrap();
        assert!(!db.is_favorite(profile.id, &show.id).unwrap());
        assert_eq!(db.list_favorites(profile.id).unwrap(), vec![film]);
        db.close().unwrap();
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn list_reflects_later_metadata_updates_without_duplicating() {
    let (db, profile) = setup();
    let mut film = movie("tt0133093", "The Matrix");
    upsert_all(&db, std::slice::from_ref(&film));
    assert!(db.add_favorite(profile.id, &film.id, NOW).unwrap());

    // A metadata re-fetch upserts the same identity with fresher
    // display data; My List joins to the media row, so it shows the
    // update in place rather than a stale snapshot or a second entry.
    film.title = "The Matrix (Remastered)".to_owned();
    film.poster_url = Some("https://example.com/poster-v2.jpg".to_owned());
    film.rating = Some(8.8);
    db.upsert_media_item(&film, NOW + 100).unwrap();

    let list = db.list_favorites(profile.id).unwrap();
    assert_eq!(list, vec![film]);
}

#[test]
fn add_requires_existing_profile_and_media_but_reads_are_graceful() {
    let (db, profile) = setup();
    let film = movie("tt0133093", "The Matrix");
    upsert_all(&db, std::slice::from_ref(&film));

    // Favoriting media that was never upserted, or under a profile
    // that was never created, is a referential error (FK violation) —
    // a My List toggle must upsert/create first, not silently store a
    // dangling row. Neither failed add leaves anything behind.
    let missing_media = MediaId::imdb("tt9999999").unwrap();
    assert!(db.add_favorite(profile.id, &missing_media, NOW).is_err());
    let ghost = Profile::new("Ghost"); // id minted, never created
    assert!(db.add_favorite(ghost.id, &film.id, NOW).is_err());
    assert!(db.list_favorites(profile.id).unwrap().is_empty());
    assert!(!db.is_favorite(profile.id, &film.id).unwrap());

    // Reads/removes against unknown ids are graceful no-ops, so UI
    // state checks never need existence pre-checks.
    assert!(!db.is_favorite(ghost.id, &film.id).unwrap());
    assert!(!db.is_favorite(profile.id, &missing_media).unwrap());
    assert!(db.list_favorites(ghost.id).unwrap().is_empty());
    assert!(!db.remove_favorite(ghost.id, &film.id).unwrap());
    assert!(!db.remove_favorite(profile.id, &missing_media).unwrap());
}
