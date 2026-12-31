//! Adversarial QA (Workstream G): hostile/broken metadata at the pure
//! domain layer. Tests named `regression_*` pin defects that were
//! documented as `bug_*` (asserting the old bad behavior) and have
//! since been fixed; all other tests assert behavior that held up
//! under attack.

use lighthouse_core::{
    aggregate_statistics, episode_key, evaluate_smart_rules, finished_threshold_secs, is_finished,
    Collection, Episode, MatchMode, MediaId, MediaItem, MediaKind, Profile, Season, SmartCandidate,
    SmartCollectionRules, SmartRule, StatisticsRecord, StatisticsRecordSource, WatchProgress,
    FINISHED_THRESHOLD_MIN_FRACTION,
};

fn item(title: &str) -> MediaItem {
    MediaItem::new(MediaId::imdb("tt0000001").unwrap(), MediaKind::Movie, title)
}

#[test]
fn arabic_rtl_and_mixed_direction_titles_are_valid() {
    // Legitimate RTL metadata must not be rejected by hardening.
    for title in [
        "فيلم عربي",
        "The فيلم (2024)",
        "\u{200f}فيلم\u{200e} (2024)", // RLM/LRM marks are legitimate
        "\u{2067}فيلم\u{2069}",        // bidi isolates are legitimate
        "🎬🍿",
    ] {
        assert!(item(title).validate().is_ok(), "{title:?}");
    }
}

#[test]
fn regression_control_chars_and_bidi_overrides_rejected() {
    // Was BUG (low, core): validate() only checked non-empty, so
    // NUL/ESC/BEL and bidi-override spoofing characters in addon
    // titles survived into the DB/UI/logs. Now C0/C1/DEL controls
    // and U+202A..=U+202E are rejected in every display field.
    assert!(item("Evil\u{0}\u{1b}[31m\u{7}").validate().is_err());
    assert!(item("Safe\u{202e}exe.gpj").validate().is_err());
    for c in ['\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}'] {
        assert!(
            item(&format!("a{c}b")).validate().is_err(),
            "U+{:04X}",
            c as u32
        );
    }
    for c in ['\u{7f}', '\u{85}', '\u{9f}', '\t', '\n'] {
        assert!(
            item(&format!("a{c}b")).validate().is_err(),
            "U+{:04X}",
            c as u32
        );
    }
    // Construction rejects them too (MediaId::new validates).
    assert!(MediaId::new("imdb", "tt1\u{0}\u{1b}").is_err());
    assert!(MediaId::new("imdb", "tt1\u{202e}").is_err());
    // Genres, artwork URLs, profile/collection/season/episode text.
    let mut it = item("X");
    it.genres = vec!["Dra\u{1b}ma".into()];
    assert!(it.validate().is_err());
    it.genres = vec!["Drama".into()];
    it.poster_url = Some("https://example.org/\u{0}".into());
    assert!(it.validate().is_err());
    assert!(Profile::new("Evil\u{202e}").validate().is_err());
    let profile = Profile::new("P");
    assert!(Collection::new(profile.id, "Evil\u{7}").validate().is_err());
    let mut season = Season::new(MediaId::imdb("tt1").unwrap(), 1);
    season.title = Some("Book\u{202e}One".into());
    assert!(season.validate().is_err());
    let ep = Episode::new(MediaId::imdb("tt1").unwrap(), 1, 1, "E\u{0}");
    assert!(ep.validate().is_err());
    // Descriptions are multi-line: tab/newline/CR stay legal,
    // other controls and bidi overrides do not.
    let mut it = item("X");
    it.description = Some("line one\n\tline two\r\n".into());
    assert!(it.validate().is_ok());
    it.description = Some("bad\u{1b}[31m".into());
    assert!(it.validate().is_err());
    it.description = Some("bad\u{202e}".into());
    assert!(it.validate().is_err());
}

#[test]
fn regression_unbounded_strings_and_genre_lists_rejected() {
    // Was BUG (medium, core/metadata): no length/count caps in
    // validate(), so a ~4 MiB title or ~100k genres were stored
    // verbatim. Every field now has a generous cap; each is
    // checked independently, at-cap accepted, over-cap rejected.
    let mut big = item(&"x".repeat(1_000_000));
    big.description = Some("y".repeat(1_000_000));
    big.genres = (0..50_000).map(|i| format!("genre-{i}")).collect();
    assert!(big.validate().is_err());

    assert!(item(&"x".repeat(512)).validate().is_ok());
    assert!(item(&"x".repeat(513)).validate().is_err());

    let mut it = item("X");
    it.description = Some("y".repeat(8_192));
    assert!(it.validate().is_ok());
    it.description = Some("y".repeat(8_193));
    assert!(it.validate().is_err());

    it.description = None;
    it.genres = (0..32).map(|i| format!("genre-{i}")).collect();
    assert!(it.validate().is_ok());
    it.genres.push("one-too-many".into());
    assert!(it.validate().is_err());
    it.genres = vec!["g".repeat(128)];
    assert!(it.validate().is_ok());
    it.genres = vec!["g".repeat(129)];
    assert!(it.validate().is_err());
    it.genres = vec!["  ".into()];
    assert!(it.validate().is_err(), "empty genre label");

    it.genres = Vec::new();
    it.poster_url = Some(format!("https://example.org/{}.jpg", "p".repeat(2_048)));
    assert!(it.validate().is_err(), "over-long artwork URL");

    assert!(MediaId::new("imdb", "t".repeat(512)).is_ok());
    assert!(MediaId::new("imdb", "t".repeat(513)).is_err());
    assert!(MediaId::new("p".repeat(64), "tt1").is_ok());
    assert!(MediaId::new("p".repeat(65), "tt1").is_err());

    assert!(Profile::new("n".repeat(128)).validate().is_ok());
    assert!(Profile::new("n".repeat(129)).validate().is_err());
    assert!(Profile::new("n".repeat(1_000_000)).validate().is_err());

    let profile = Profile::new("P");
    assert!(Collection::new(profile.id, "c".repeat(513))
        .validate()
        .is_err());
    let mut coll = Collection::new(profile.id, "C");
    coll.description = Some("d".repeat(8_193));
    assert!(coll.validate().is_err());
}

#[test]
fn regression_artwork_url_rejects_credentialed_and_confusable_shapes() {
    // Was pinned as accepted (cheap shape check, full gate at
    // fetch time). Team 11 meta audit: the metadata mapping layer
    // already drops credentialed artwork because the fetch gate
    // refuses userinfo — storing it via any other path only
    // persists credentials at rest in a dead URL. Core validate()
    // is now the backstop for that rule, plus whitespace anywhere
    // and backslash authority confusion. Private/loopback hosts
    // still pass: that is the fetch-time egress gate's call (a
    // confirmed-local addon may legitimately serve artwork), and
    // validate() must not be mistaken for an egress check.
    let mut it = item("X");
    for url in [
        "https://user:pass@169.254.169.254/p.jpg",
        "https://user:pass@example.org/p.jpg",
        "https://exa mple.org/p.jpg",
        "https://example.org/a b.jpg",
        "https://example.org\\@evil.example/p.jpg",
        "https://example.org/\u{0}",
    ] {
        it.poster_url = Some(url.to_owned());
        assert!(it.validate().is_err(), "{url}");
    }
    it.poster_url = Some("http://127.0.0.1:2375/p.jpg".into());
    assert!(it.validate().is_ok(), "egress is fetch-time, not core");
    it.poster_url = Some("https://example.org/@user/p.jpg".into());
    assert!(it.validate().is_ok(), "@ in path is not userinfo");
}

#[test]
fn absurd_year_rating_rejected_but_boundaries_held() {
    let mut it = item("X");
    for (year, ok) in [
        (0, false),
        (1887, false),
        (1888, true),
        (2100, true),
        (2101, false),
        (u16::MAX, false),
    ] {
        it.year = Some(year);
        assert_eq!(it.validate().is_ok(), ok, "year {year}");
    }
    it.year = None;
    for (rating, ok) in [
        (-0.1, false),
        (0.0, true),
        (10.0, true),
        (10.1, false),
        (f32::NAN, false),
        (f32::INFINITY, false),
    ] {
        it.rating = Some(rating);
        assert_eq!(it.validate().is_ok(), ok, "rating {rating}");
    }
}

#[test]
fn regression_episode_absurd_fields_rejected() {
    // Was BUG (low, core): runtime/air_date/season had no sanity
    // bounds. Numbering, runtime, and air date are now bounded;
    // boundaries are generous (absolute episode numbering, a
    // week-long runtime) so real provider data still passes.
    let mut ep = Episode::new(MediaId::imdb("tt1").unwrap(), u32::MAX, u32::MAX, "E");
    ep.runtime_secs = Some(u32::MAX); // ~136 years
    ep.air_date = Some("9999-99-99 not a date".into());
    assert!(ep.validate().is_err());

    let ep_at = |season: u32, episode: u32| {
        Episode::new(MediaId::imdb("tt1").unwrap(), season, episode, "E")
    };
    assert!(ep_at(0, 1).validate().is_ok(), "season 0 = specials");
    assert!(ep_at(10_000, 100_000).validate().is_ok());
    assert!(ep_at(10_001, 1).validate().is_err());
    assert!(ep_at(1, 100_001).validate().is_err());
    assert!(ep_at(1, 0).validate().is_err());

    let mut ep = ep_at(1, 1);
    for (runtime, ok) in [
        (0, false),
        (1, true),
        (7 * 24 * 60 * 60, true),
        (7 * 24 * 60 * 60 + 1, false),
        (u32::MAX, false),
    ] {
        ep.runtime_secs = Some(runtime);
        assert_eq!(ep.validate().is_ok(), ok, "runtime {runtime}");
    }
    ep.runtime_secs = None;
    for (date, ok) in [
        ("1994-09-22", true),
        ("2024-02-29", true),  // leap day
        ("2023-02-29", false), // not a leap year
        ("2024-99-99", false),
        ("2024-13-01", false),
        ("2024-00-10", false),
        ("2024-01-00", false),
        ("2024-04-31", false),
        ("1887-12-31", false),
        ("2100-12-31", true),
        ("2101-01-01", false),
        ("9999-99-99 not a date", false),
        ("2024/01/01", false),
        ("2024-1-1", false),
        ("", false),
    ] {
        ep.air_date = Some(date.into());
        assert_eq!(ep.validate().is_ok(), ok, "air_date {date:?}");
    }

    let season = Season::new(MediaId::imdb("tt1").unwrap(), u32::MAX);
    assert!(season.validate().is_err());
    assert!(Season::new(MediaId::imdb("tt1").unwrap(), 10_000)
        .validate()
        .is_ok());
    assert_eq!(episode_key(0, 0), "s00e00");
}

#[test]
fn serde_bypass_still_needs_validate_and_duplicates_survive() {
    // Deserialization bypasses constructors (documented); pin that a
    // hostile stored blob yields values validate() rejects, and that
    // duplicate collection members are NOT deduped by validate().
    let bad: MediaItem = serde_json::from_str(
        r#"{"id":{"provider":"BAD PROVIDER","external_id":""},
            "kind":"movie","title":"  ","year":1200,"rating":99.0,
            "poster_url":"file:///etc/passwd"}"#,
    )
    .unwrap();
    assert!(bad.validate().is_err());

    let profile = Profile::new("P");
    let mut coll = Collection::new(profile.id, "C");
    let id = MediaId::imdb("tt1").unwrap();
    coll.item_ids = vec![id.clone(), id.clone(), id];
    assert!(
        coll.validate().is_ok(),
        "BUG(low): duplicate members validate"
    );
}

#[test]
fn wrong_typed_json_fails_closed() {
    for json in [
        r#"{"id":"tt1","kind":"movie","title":"X"}"#, // id not object
        r#"{"id":{"provider":"imdb","external_id":42},"kind":"movie","title":"X"}"#,
        r#"{"id":{"provider":"imdb","external_id":"tt1"},"kind":"MOVIE","title":"X"}"#,
        r#"{"id":{"provider":"imdb","external_id":"tt1"},"kind":"movie","title":null}"#,
        r#"{"id":{"provider":"imdb","external_id":"tt1"},"kind":"movie","title":"X","year":"1999"}"#,
        r#"{"id":{"provider":"imdb","external_id":"tt1"},"kind":"movie","title":"X","genres":"Drama"}"#,
    ] {
        assert!(serde_json::from_str::<MediaItem>(json).is_err(), "{json}");
    }
    // Deeply nested junk: serde_json recursion limit, no stack overflow.
    let nested = "[".repeat(10_000);
    assert!(serde_json::from_str::<serde_json::Value>(&nested).is_err());
}

#[test]
fn playback_absurd_values() {
    assert!(WatchProgress::new(f64::NAN, 100.0).is_err());
    assert!(WatchProgress::new(0.0, f64::INFINITY).is_err());
    assert!(WatchProgress::new(-1.0, 100.0).is_err());
    let over = WatchProgress::new(1e308, 3600.0).unwrap();
    assert_eq!(over.position_secs, 3600.0, "overshoot clamped");
    assert!(!is_finished(-100.0, 3600.0));
    assert!(!is_finished(f64::INFINITY, 3600.0));
    // Serde-bypassed negative progress: fraction clamps, never panics.
    let neg: WatchProgress =
        serde_json::from_str(r#"{"position_secs":-50.0,"duration_secs":100.0}"#).unwrap();
    assert!(neg.validate().is_err());
    assert_eq!(neg.fraction(), 0.0);
    assert_eq!(neg.remaining_secs(), 150.0);
}

#[test]
fn very_short_items_finished_floor() {
    // LIB-3: the finished-threshold floor is proportional —
    // min(30 s, 10% of duration) — not a flat 30 s. The old floor
    // finished a 20 s clip 1 s in and a 60 s clip at 31 s, so shorts
    // could barely be in-progress; now the threshold never exceeds
    // 10% of the runtime, and at 5 minutes and up the full 30 s
    // floor applies unchanged.
    assert_eq!(FINISHED_THRESHOLD_MIN_FRACTION, 0.10);
    assert_eq!(finished_threshold_secs(20.0), Some(2.0));
    assert_eq!(finished_threshold_secs(60.0), Some(6.0));
    assert_eq!(finished_threshold_secs(120.0), Some(12.0));
    assert_eq!(finished_threshold_secs(300.0), Some(30.0));
    assert_eq!(finished_threshold_secs(600.0), Some(30.0));

    // 20 s clip: finished only in the last 2 s (at 90%).
    assert!(!is_finished(0.0, 20.0));
    assert!(!is_finished(1.0, 20.0));
    assert!(WatchProgress::new(5.0, 20.0).unwrap().is_in_progress());
    assert!(!is_finished(17.0, 20.0));
    assert!(is_finished(18.0, 20.0));

    // 60 s clip: finished only in the last 6 s, not at 31 s.
    assert!(!is_finished(31.0, 60.0));
    assert!(!is_finished(53.0, 60.0));
    assert!(is_finished(54.0, 60.0));

    // 2-minute short: finished only in the last 12 s, not at 75%.
    assert!(!is_finished(90.0, 120.0));
    assert!(!is_finished(107.0, 120.0));
    assert!(is_finished(108.0, 120.0));

    // 5-minute item: the full 30 s floor, as before.
    assert!(!is_finished(269.0, 300.0));
    assert!(is_finished(270.0, 300.0));
}

fn record(id: &str, pos: f64, dur: f64, at: i64) -> StatisticsRecord {
    StatisticsRecord {
        media_id: MediaId::imdb(id).unwrap(),
        kind: MediaKind::Movie,
        title: format!("T{id}"),
        genres: vec!["Drama".into()],
        episode_key: String::new(),
        position_secs: pos,
        duration_secs: dur,
        at,
        source: StatisticsRecordSource::History,
    }
}

#[test]
fn completion_rate_never_exceeds_one_for_short_items() {
    // Regression: finished-at-position-0 used to make finished/started
    // exceed 100%; the unstarted guard in is_finished closes it.
    let records = vec![
        record("tt1", 0.0, 20.0, 1_700_000_000), // finished, not started
        record("tt2", 3600.0, 3600.0, 1_700_000_000), // finished + started
    ];
    let stats = aggregate_statistics(&records, 1_700_000_100);
    assert_eq!(stats.finished_units, 1);
    assert_eq!(stats.started_units, 1);
    assert_eq!(stats.completion_rate, Some(1.0));
}

#[test]
fn statistics_extremes_do_not_panic() {
    let records = vec![
        record("tt1", 1e308, f64::INFINITY, i64::MAX),
        record("tt2", f64::NAN, 100.0, i64::MIN),
        record("tt3", -5.0, -100.0, 0),
        record("tt4", 100.0, 100.0, i64::MIN),
    ];
    let stats = aggregate_statistics(&records, i64::MIN);
    assert!(stats.estimated_watched_secs.is_finite() || stats.estimated_watched_secs > 0.0);
    let stats = aggregate_statistics(&records, i64::MAX);
    let _ = stats.current_streak_days;
    // 10k records aggregate quickly and deterministically.
    let many: Vec<_> = (0..10_000)
        .map(|i| record(&format!("tt{i:07}"), 1800.0, 3600.0, 1_700_000_000 + i))
        .collect();
    let a = aggregate_statistics(&many, 1_700_100_000);
    let mut reversed = many.clone();
    reversed.reverse();
    let b = aggregate_statistics(&reversed, 1_700_100_000);
    assert_eq!(a.started_units, 10_000);
    assert_eq!(a.estimated_watched_secs, b.estimated_watched_secs);
}

#[test]
fn smart_rules_hostile_inputs() {
    // Unknown version / rule type / fields fail closed (documented).
    for json in [
        r#"{"version":999,"match_mode":"all","rules":[{"type":"favorite"}]}"#,
        r#"{"version":1,"match_mode":"all","rules":[{"type":"regex","pattern":".*"}]}"#,
        r#"{"version":1,"match_mode":"all","rules":[],"extra":1}"#,
        r#"{"version":1,"match_mode":"all","rules":[{"type":"genre","genre":""}]}"#,
    ] {
        let parsed: Result<SmartCollectionRules, _> = serde_json::from_str(json);
        assert!(
            parsed.map(|r| r.validate().is_err()).unwrap_or(true),
            "{json}"
        );
    }
    // Arabic genre matching is exact after trim/lowercase; huge candidate
    // genre lists still evaluate.
    let mut it = item("X");
    it.genres = vec!["دراما".into(), "x".repeat(100_000)];
    let cand = SmartCandidate::new(it);
    let rules = SmartCollectionRules::new(
        MatchMode::All,
        vec![SmartRule::Genre {
            genre: " دراما ".into(),
            negated: false,
        }],
    );
    assert_eq!(evaluate_smart_rules(&rules, [&cand]).len(), 1);
    // NaN rating candidate never matches a rating rule.
    let mut nan_item = item("Y");
    nan_item.rating = Some(f32::NAN);
    let cand = SmartCandidate::new(nan_item);
    let rules = SmartCollectionRules::new(
        MatchMode::All,
        vec![SmartRule::Rating {
            min: Some(0.0),
            max: None,
        }],
    );
    assert!(evaluate_smart_rules(&rules, [&cand]).is_empty());
}

#[test]
fn large_collection_dedup_is_quadratic_but_correct() {
    // 10k adds with linear contains() each: correct, O(n^2). No timing
    // assert (flaky); documented in ADVERSARIAL_QA as suspected perf.
    let profile = Profile::new("P");
    let mut coll = Collection::new(profile.id, "Big");
    for i in 0..10_000 {
        assert!(coll.add_item(MediaId::imdb(format!("tt{i:07}")).unwrap()));
    }
    assert!(!coll.add_item(MediaId::imdb("tt0000001").unwrap()));
    assert_eq!(coll.item_ids.len(), 10_000);
}
