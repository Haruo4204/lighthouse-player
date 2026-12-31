//! What an actor, director or writer has worked on.
//!
//! Extensions search titles, and few of them know people. Wikidata does:
//! it is open (CC0), needs no key, and gives every title its IMDb ID, the
//! one extensions share. Only the name that was asked for is sent.
//! <https://www.wikidata.org/wiki/Wikidata:Data_access>

use std::collections::{HashMap, HashSet};

use lighthouse_core::{MediaId, MediaItem, MediaKind};
use serde_json::{json, Value};
use url::Url;

use crate::image_cache::sha256_hex;
use crate::service::{
    expiry, now_secs, unwrap_cached_payload, wrap_cached_payload, MetadataService, ServiceError,
};
use crate::title_facts::is_imdb_id;

const SEARCH: &str = "https://www.wikidata.org/w/api.php";
const FACTS: &str = "https://query.wikidata.org/sparql";
const FRESH_SECS: i64 = 7 * 24 * 60 * 60;
const KEEP_SECS: i64 = 60 * 24 * 60 * 60;
const MAX_NAME: usize = 80;
/// One name can belong to several people.
const CANDIDATES: usize = 6;
const MAX_TITLES: usize = 400;
/// Fewer credits than this is somebody who once appeared as themselves.
/// It matters for a search, where the words may not be a name at all.
const KNOWN_FOR: usize = 3;

#[derive(Debug, Clone, PartialEq)]
pub struct Person {
    pub name: String,
    /// Such as "American actor (born 1970)".
    pub about: Option<String>,
    /// Best known first.
    pub titles: Vec<MediaItem>,
}

fn same_name(a: &str, b: &str) -> bool {
    let key = |name: &str| {
        name.chars()
            .flat_map(char::to_lowercase)
            .filter(|c| c.is_alphanumeric())
            .collect::<String>()
    };
    key(a) == key(b)
}

fn is_entity(id: &str) -> bool {
    id.strip_prefix('Q').is_some_and(|digits| {
        !digits.is_empty() && digits.len() < 13 && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

/// `(id, name, description)` of everything that could be the person. `exact`
/// keeps only what is called just that.
fn candidates(found: &Value, name: &str, exact: bool) -> Vec<(String, String, Option<String>)> {
    found
        .get("search")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let id = entry.get("id")?.as_str().filter(|id| is_entity(id))?;
            let label = entry.get("label")?.as_str()?;
            let matched = entry.pointer("/match/text").and_then(Value::as_str);
            if exact
                && !same_name(label, name)
                && !matched.is_some_and(|text| same_name(text, name))
            {
                return None;
            }
            let about = entry.get("description").and_then(Value::as_str);
            Some((id.to_owned(), label.to_owned(), about.map(str::to_owned)))
        })
        .take(CANDIDATES)
        .collect()
}

fn credits_query(ids: &[&str]) -> String {
    let people: Vec<String> = ids.iter().map(|id| format!("wd:{id}")).collect();
    format!(
        r#"SELECT ?p ?imdb ?links ?en ?mul ?about (MIN(?t) AS ?date) (GROUP_CONCAT(DISTINCT ?c;separator=" ") AS ?kinds) WHERE {{
 VALUES ?p {{ {} }} ?p wdt:P31 wd:Q5.
 VALUES ?role {{ wdt:P161 wdt:P725 wdt:P57 wdt:P170 wdt:P58 }}
 ?f ?role ?p; wdt:P345 ?imdb; wdt:P31 ?c; wikibase:sitelinks ?links.
 OPTIONAL{{?f rdfs:label ?en FILTER(LANG(?en)="en")}} OPTIONAL{{?f rdfs:label ?mul FILTER(LANG(?mul)="mul")}}
 OPTIONAL{{?f schema:description ?about FILTER(LANG(?about)="en")}} OPTIONAL{{?f wdt:P577|wdt:P580 ?t}}
}} GROUP BY ?p ?f ?imdb ?links ?en ?mul ?about ORDER BY DESC(?links) LIMIT {MAX_TITLES}"#,
        people.join(" ")
    )
}

/// Film or show. Single episodes, seasons, characters and events are neither.
fn kind(kinds: &str, about: &str) -> Option<MediaKind> {
    const SHOWS: [&str; 6] = [
        "Q5398426",
        "Q1259759",
        "Q581714",
        "Q117467246",
        "Q63952888",
        "Q526877",
    ];
    const FILMS: [&str; 10] = [
        "Q11424",
        "Q24869",
        "Q202866",
        "Q20650540",
        "Q506240",
        "Q24862",
        "Q17517379",
        "Q117209498",
        "Q93204",
        "Q229390",
    ];
    let is = |known: &[&str]| {
        kinds
            .split_whitespace()
            .any(|url| known.iter().any(|id| url.rsplit('/').next() == Some(id)))
    };
    let about = about.to_lowercase();
    let says = |words: &[&str]| words.iter().any(|word| about.contains(word));
    if is(&["Q21191270", "Q3464665"]) || says(&["episode of", "season of", "character"]) {
        None
    } else if is(&SHOWS) {
        Some(MediaKind::Series)
    } else if is(&FILMS) {
        Some(MediaKind::Movie)
    } else if says(&["television series", "tv series", "miniseries", "sitcom"]) {
        Some(MediaKind::Series)
    } else if says(&["film"]) && !says(&["film series", "festival", "award"]) {
        Some(MediaKind::Movie)
    } else {
        None
    }
}

/// The titles of the candidate who has the most of them, or who is credited
/// on `title`. Returns the candidate's entity ID too.
fn best(credits: &Value, title: Option<&str>) -> Option<(String, Vec<MediaItem>)> {
    let mut people: HashMap<&str, (Vec<MediaItem>, HashSet<&str>)> = HashMap::new();
    for row in credits.pointer("/results/bindings")?.as_array()? {
        let value = |key: &str| {
            row.pointer(&format!("/{key}/value"))
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        };
        let (Some(person), Some(imdb), Some(name)) = (
            value("p").and_then(|url| url.rsplit('/').next()),
            value("imdb").filter(|id| is_imdb_id(id)),
            value("en").or_else(|| value("mul")),
        ) else {
            continue;
        };
        let about = value("about");
        let Some(kind) = kind(
            value("kinds").unwrap_or_default(),
            about.unwrap_or_default(),
        ) else {
            continue;
        };
        let (titles, seen) = people.entry(person).or_default();
        if !seen.insert(imdb) {
            continue;
        }
        let Ok(id) = MediaId::imdb(imdb) else {
            continue;
        };
        let mut item = MediaItem::new(id, kind, name);
        item.year = value("date")
            .and_then(|date| date.get(..4)?.parse().ok())
            .filter(|year| (1870..2200).contains(year));
        item.description = about.map(|text| {
            let mut letters = text.chars();
            letters.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(letters).collect()
            })
        });
        titles.push(item);
    }
    people
        .into_iter()
        .max_by_key(|(id, (titles, seen))| {
            let credited = title.is_some_and(|title| seen.contains(title));
            (credited, titles.len(), std::cmp::Reverse(*id))
        })
        .map(|(id, (titles, _))| (id.to_owned(), titles))
}

impl MetadataService {
    /// The person called `name`. `title` is the IMDb ID of a title they are
    /// credited on, and tells namesakes apart. Without one the words come from
    /// a search and count only if they are somebody's whole name.
    pub async fn person(
        &self,
        name: &str,
        title: Option<&str>,
        search: bool,
    ) -> Result<Option<Person>, ServiceError> {
        let address = |raw| Url::parse(raw).expect("constant URL");
        self.person_from(&address(SEARCH), &address(FACTS), name, title, search)
            .await
    }

    pub(crate) async fn person_from(
        &self,
        names: &Url,
        facts: &Url,
        name: &str,
        title: Option<&str>,
        search: bool,
    ) -> Result<Option<Person>, ServiceError> {
        let name = name.trim();
        if name.chars().count() < 3 || name.len() > MAX_NAME {
            return Ok(None);
        }
        let title = title.filter(|id| is_imdb_id(id));
        let key = format!(
            "person:v1|{}",
            sha256_hex(
                format!(
                    "{}|{}|{search}",
                    name.to_lowercase(),
                    title.unwrap_or_default()
                )
                .as_bytes()
            )
        );
        let flight = self.inflight_gate(&key);
        let _guard = flight.gate.lock().await;
        let now = now_secs();
        let saved = self
            .lock_db()?
            .get_cached_metadata(&key, now)
            .ok()
            .flatten()
            .map(|payload| unwrap_cached_payload(payload, now));
        if let Some((payload, fresh_until)) = &saved {
            if *fresh_until > now {
                return Ok(read(payload));
            }
        }
        match self.find_person(names, facts, name, title, search).await {
            Ok(person) => {
                let payload = person.as_ref().map_or_else(
                    || json!({ "nobody": true }),
                    |person| json!({ "name": person.name, "about": person.about, "titles": person.titles }),
                );
                if let Ok(db) = self.lock_db() {
                    let _ = db.put_cached_metadata(
                        &key,
                        &wrap_cached_payload(&payload, expiry(now, FRESH_SECS)),
                        now,
                        expiry(now, KEEP_SECS),
                    );
                }
                Ok(person)
            }
            Err(error) => match saved.and_then(|(payload, _)| read(&payload)) {
                Some(person) => Ok(Some(person)),
                None => Err(error),
            },
        }
    }

    async fn find_person(
        &self,
        names: &Url,
        facts: &Url,
        name: &str,
        title: Option<&str>,
        search: bool,
    ) -> Result<Option<Person>, ServiceError> {
        let arabic = name.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c));
        let mut url = names.clone();
        url.query_pairs_mut()
            .append_pair("action", "wbsearchentities")
            .append_pair("format", "json")
            .append_pair("type", "item")
            .append_pair("limit", "10")
            .append_pair("language", if arabic { "ar" } else { "en" })
            .append_pair("uselang", "en")
            .append_pair("search", name);
        let mut answer: Value = self.guide_json(&url).await?;
        // It says that it is busy with an ordinary answer that has no results in it.
        if answer.get("search").is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(900)).await;
            answer = self.guide_json(&url).await?;
        }
        if answer.get("search").is_none() {
            let code = answer.pointer("/error/code").and_then(Value::as_str);
            return Err(ServiceError::InvalidResponse(format!(
                "people search: {}",
                code.unwrap_or("no results field")
            )));
        }
        let found = candidates(&answer, name, search);
        if found.is_empty() {
            return Ok(None);
        }
        let ids: Vec<&str> = found.iter().map(|(id, _, _)| id.as_str()).collect();
        let mut url = facts.clone();
        url.query_pairs_mut()
            .append_pair("format", "json")
            .append_pair("query", &credits_query(&ids));
        let Some((id, titles)) = best(&self.guide_json(&url).await?, title) else {
            return Ok(None);
        };
        if titles.is_empty() || (search && titles.len() < KNOWN_FOR) {
            return Ok(None);
        }
        Ok(found
            .into_iter()
            .find(|(found, _, _)| *found == id)
            .map(|(_, name, about)| Person {
                name,
                about,
                titles,
            }))
    }
}

fn read(payload: &Value) -> Option<Person> {
    Some(Person {
        name: payload.get("name")?.as_str()?.to_owned(),
        about: payload
            .get("about")
            .and_then(Value::as_str)
            .map(str::to_owned),
        titles: serde_json::from_value(payload.get("titles")?.clone()).ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(person: &str, imdb: &str, name: &str, class: &str, about: &str) -> Value {
        json!({
            "p": { "value": format!("http://www.wikidata.org/entity/{person}") },
            "imdb": { "value": imdb }, "en": { "value": name }, "about": { "value": about },
            "kinds": { "value": format!("http://www.wikidata.org/entity/{class}") },
            "date": { "value": "1997-12-05T00:00:00Z" },
        })
    }

    #[test]
    fn films_and_shows_are_kept_and_the_rest_is_not() {
        let credits = json!({ "results": { "bindings": [
            row("Q1", "tt0119217", "Good Will Hunting", "Q11424", "1997 film by Gus Van Sant"),
            row("Q1", "tt0119217", "Good Will Hunting", "Q11424", "again"),
            row("Q1", "tt0903747", "Breaking Bad", "Q5398426", "American television series"),
            row("Q1", "tt0959621", "Pilot", "Q21191270", "episode of Breaking Bad"),
            row("Q1", "nm0000001", "Not a title", "Q11424", "film"),
            row("Q1", "tt1111111", "Odd class", "Q999", "2001 film"),
            row("Q1", "tt2222222", "A ceremony", "Q998", "award"),
        ] } });
        let (id, titles) = best(&credits, None).unwrap();
        assert_eq!(id, "Q1");
        let names: Vec<_> = titles.iter().map(|t| (t.title.as_str(), t.kind)).collect();
        assert_eq!(
            names,
            [
                ("Good Will Hunting", MediaKind::Movie),
                ("Breaking Bad", MediaKind::Series),
                ("Odd class", MediaKind::Movie)
            ]
        );
        assert_eq!(titles[0].year, Some(1997));
        assert_eq!(titles[0].id.to_string(), "imdb:tt0119217");
    }

    #[test]
    fn namesakes_are_told_apart() {
        let credits = json!({ "results": { "bindings": [
            row("Q1", "tt0000011", "One", "Q11424", ""),
            row("Q1", "tt0000012", "Two", "Q11424", ""),
            row("Q2", "tt0000021", "Other", "Q11424", ""),
        ] } });
        assert_eq!(best(&credits, None).unwrap().0, "Q1");
        assert_eq!(best(&credits, Some("tt0000021")).unwrap().0, "Q2");
    }

    #[test]
    fn a_search_needs_the_whole_name() {
        let found = json!({ "search": [
            { "id": "Q175535", "label": "Matt Damon", "description": "American actor (born 1970)",
              "match": { "text": "Matt Damon" } },
            { "id": "Q17087969", "label": "Matt Damon filmography", "match": { "text": "Matt Damon filmography" } },
            { "id": "bad} id", "label": "Matt Damon" },
        ] });
        assert_eq!(candidates(&found, "matt  damon", true).len(), 1);
        assert_eq!(candidates(&found, "matt", true).len(), 0);
        assert_eq!(candidates(&found, "Matt Damon", false).len(), 2);
    }

    /// Needs the internet:
    /// `cargo test -p lighthouse-metadata people_live -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn people_live() {
        let service =
            MetadataService::new(lighthouse_db::Database::open_in_memory().unwrap()).unwrap();
        for (name, title, search) in [
            ("Gus Van Sant", Some("tt0119217"), false),
            ("matt damon", None, true),
            ("Hayao Miyazaki", None, true),
            ("Zendaya", None, true),
            ("عادل إمام", None, true),
            ("Vince Gilligan", None, true),
            ("dune", None, true),
            ("the office", None, true),
            ("matt", None, true),
        ] {
            let started = std::time::Instant::now();
            let person = service.person(name, title, search).await;
            println!(
                "{name}: {:?} in {:?}",
                person.map(|p| p.map(|p| (
                    p.name,
                    p.about,
                    p.titles.len(),
                    p.titles
                        .iter()
                        .take(6)
                        .map(|t| t.title.clone())
                        .collect::<Vec<_>>()
                ))),
                started.elapsed()
            );
        }
    }
}
