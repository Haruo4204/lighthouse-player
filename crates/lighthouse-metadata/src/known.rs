//! Facts about titles that catalogs mention in passing: other names, how
//! widely a title is watched, its original language. Collected while
//! catalogs are read and kept in memory for sorting, search and playback.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, RwLock};

use lighthouse_addon::MetaPreview;

const MOST: usize = 60_000;
const NAMES: usize = 12;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Known {
    /// Every other name, for search.
    pub names: Vec<String>,
    english: Option<String>,
    original: Option<String>,
    /// ISO release date.
    pub released: Option<String>,
    /// How popular the title is these days; comparable within one provider.
    pub popularity: Option<f32>,
    /// Viewers right now.
    pub watching: Option<f32>,
    /// Enough people know the title for its rating to mean something.
    pub proven: bool,
    /// Original language as a two-letter code, when it is not in doubt.
    pub language: Option<&'static str>,
}

static KNOWN: LazyLock<RwLock<HashMap<String, Known>>> = LazyLock::new(RwLock::default);
static ORIGINAL_TITLES: AtomicBool = AtomicBool::new(false);

/// Show titles in their original language instead of English.
pub fn show_original_titles(original: bool) {
    ORIGINAL_TITLES.store(original, Ordering::Relaxed);
}

pub fn known(id: &str) -> Option<Known> {
    KNOWN
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .cloned()
}

/// `title` in the language the viewer reads titles in.
pub fn shown_title(id: &str, title: &str) -> String {
    let known = KNOWN.read().unwrap_or_else(|e| e.into_inner());
    known
        .get(id)
        .and_then(|known| {
            if ORIGINAL_TITLES.load(Ordering::Relaxed) {
                known.original.clone()
            } else {
                known.english.clone()
            }
        })
        .unwrap_or_else(|| title.to_owned())
}

/// The English and the original name, for a title that has both.
pub(crate) fn main_names(id: &str) -> [Option<String>; 2] {
    let known = KNOWN.read().unwrap_or_else(|e| e.into_inner());
    known.get(id).map_or([None, None], |known| {
        [known.english.clone(), known.original.clone()]
    })
}

/// Whether `test` accepts any name of a title.
pub(crate) fn any_name(id: &str, title: &str, mut test: impl FnMut(&str) -> bool) -> bool {
    test(title)
        || KNOWN
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .is_some_and(|known| known.names.iter().any(|name| test(name)))
}

fn latin(name: &str) -> bool {
    name.chars().any(|c| c.is_ascii_alphabetic())
}

/// The language of a film or show, from where it was made. Countries with
/// several film languages, and co-productions, are left open.
fn spoken_in(country: &str) -> Option<&'static str> {
    Some(match country.trim() {
        "Japan" | "JP" => "ja",
        "South Korea" | "Korea" | "KR" => "ko",
        "China" | "CN" | "Taiwan" | "TW" => "zh",
        "France" | "FR" => "fr",
        "Spain" | "ES" | "Mexico" | "MX" | "Argentina" | "AR" | "Colombia" | "CO" | "Chile" => "es",
        "Germany" | "DE" | "Austria" | "AT" => "de",
        "Italy" | "IT" => "it",
        "Turkey" | "Türkiye" | "TR" => "tr",
        "Russia" | "RU" => "ru",
        "Brazil" | "BR" | "Portugal" | "PT" => "pt",
        "Denmark" | "DK" => "da",
        "Sweden" | "SE" => "sv",
        "Norway" | "NO" => "no",
        "Poland" | "PL" => "pl",
        "Thailand" | "TH" => "th",
        "Egypt" | "EG" | "Saudi Arabia" | "SA" | "Kuwait" | "KW" => "ar",
        "United States" | "USA" | "US" | "United Kingdom" | "UK" | "GB" | "Australia" | "AU"
        | "New Zealand" | "NZ" | "Ireland" | "IE" => "en",
        _ => return None,
    })
}

const LANGUAGES: &[&str] = &[
    "ja", "ko", "zh", "fr", "es", "de", "it", "tr", "ru", "pt", "da", "sv", "no", "pl", "th", "ar",
    "en", "hi", "ta", "te", "ml", "nl", "fi", "cs", "hu", "ro", "el", "he", "fa", "uk", "id", "vi",
];

fn original_language(preview: &MetaPreview) -> Option<&'static str> {
    if preview.id.starts_with("kitsu:") {
        return Some("ja");
    }
    let stated = preview.language.as_deref().map(str::trim);
    if let Some(code) = LANGUAGES.iter().find(|code| stated == Some(**code)) {
        return Some(code);
    }
    let mut countries = preview.country.as_deref()?.split(',').map(spoken_in);
    let first = countries.next()??;
    countries.all(|other| other == Some(first)).then_some(first)
}

fn date(text: Option<&str>) -> Option<String> {
    let day = text?.get(..10)?;
    (day.is_ascii() && day.as_bytes()[4] == b'-').then(|| day.to_owned())
}

/// Remember what `preview` says about the title stored as `id`.
pub(crate) fn note(id: &str, preview: &MetaPreview) {
    let anime = preview.id.starts_with("kitsu:");
    let number = |name: &str| {
        preview
            .popularities
            .as_ref()
            .and_then(|all| all.get(name).copied())
            .filter(|value| value.is_finite() && *value > 0.0)
            .map(|value| value as f32)
    };
    let popularity = number("moviedb").or_else(|| {
        preview
            .popularity
            .as_deref()
            .and_then(|value| value.parse().ok())
            .filter(|value: &f32| value.is_finite() && *value > 0.0)
    });
    let votes = preview
        .vote_count
        .as_deref()
        .and_then(|votes| votes.parse::<u32>().ok());
    let names: Vec<String> = std::iter::once(&preview.name)
        .chain(&preview.aliases)
        .filter(|name| !name.trim().is_empty() && name.len() <= 300)
        .take(NAMES)
        .cloned()
        .collect();
    let (english, original) = if anime {
        // The English name leads this list, the romanized one follows.
        (
            preview.aliases.first().filter(|name| latin(name)).cloned(),
            preview.aliases.get(1).filter(|name| latin(name)).cloned(),
        )
    } else {
        // Known by one name only: the catalog's own name is shown.
        let original = preview
            .original_title
            .clone()
            .filter(|title| !title.trim().is_empty());
        (original.as_ref().map(|_| preview.name.clone()), original)
    };
    let fresh = Known {
        english: english.filter(|name| !name.trim().is_empty()),
        original,
        released: date(preview.released.as_deref()),
        popularity,
        watching: number("trakt"),
        proven: anime
            || votes.is_some_and(|votes| votes >= 300)
            || (votes.is_none()
                && (preview.awards.is_some() || popularity.is_some_and(|value| value >= 4.0))),
        language: original_language(preview),
        names,
    };
    let mut known = KNOWN.write().unwrap_or_else(|e| e.into_inner());
    match known.get_mut(id) {
        Some(entry) => {
            // A bare mention does not take away what a full record said.
            let old = std::mem::take(entry);
            let mut names = fresh.names;
            for name in old.names {
                if names.len() < NAMES && !names.contains(&name) {
                    names.push(name);
                }
            }
            *entry = Known {
                names,
                english: fresh.english.or(old.english),
                original: fresh.original.or(old.original),
                released: fresh.released.or(old.released),
                popularity: fresh.popularity.or(old.popularity),
                watching: fresh.watching.or(old.watching),
                proven: fresh.proven || old.proven,
                language: fresh.language.or(old.language),
            };
        }
        None => {
            if known.len() >= MOST {
                known.clear();
            }
            known.insert(id.to_owned(), fresh);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview(json: &str) -> MetaPreview {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn anime_has_an_english_name_and_is_found_by_every_name() {
        note(
            "kitsu:test1",
            &preview(
                r#"{"id":"kitsu:test1","type":"series","name":"Boku no Hero Academia",
                "aliases":["My Hero Academia","Boku no Hero Academia","僕のヒーローアカデミア"]}"#,
            ),
        );
        assert_eq!(shown_title("kitsu:test1", "x"), "My Hero Academia");
        assert!(any_name("kitsu:test1", "My Hero Academia", |name| {
            name.contains("ヒーロー")
        }));
        assert_eq!(known("kitsu:test1").unwrap().language, Some("ja"));
        assert_eq!(shown_title("kitsu:nobody", "As saved"), "As saved");
        // Without a Latin name the catalog's own name stays.
        note(
            "kitsu:test2",
            &preview(r#"{"id":"kitsu:test2","type":"series","name":"Kage","aliases":["影"]}"#),
        );
        assert_eq!(shown_title("kitsu:test2", "Kage"), "Kage");
    }

    #[test]
    fn original_language_is_only_stated_when_it_is_clear() {
        let language = |country: &str| {
            original_language(&preview(&format!(
                r#"{{"id":"tt1","type":"movie","name":"A","country":"{country}"}}"#
            )))
        };
        assert_eq!(language("South Korea"), Some("ko"));
        assert_eq!(language("United Kingdom, United States"), Some("en"));
        assert_eq!(language("United States, Japan"), None);
        assert_eq!(language("India"), None);
    }

    #[test]
    fn a_high_rating_that_nobody_backs_is_not_proven() {
        let proven = |json: &str| {
            note("tt-proven", &preview(json));
            let proven = known("tt-proven").unwrap().proven;
            KNOWN.write().unwrap().remove("tt-proven");
            proven
        };
        assert!(!proven(
            r#"{"id":"a","type":"movie","name":"A","popularities":{"moviedb":0.1}}"#
        ));
        assert!(proven(
            r#"{"id":"a","type":"movie","name":"A","awards":"Won 1 Oscar"}"#
        ));
        assert!(proven(
            r#"{"id":"a","type":"movie","name":"A","popularities":{"moviedb":26.9}}"#
        ));
        assert!(!proven(
            r#"{"id":"a","type":"movie","name":"A","popularity":90,"voteCount":12}"#
        ));
    }
}
