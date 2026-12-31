//! Local taste model for Home.
//!
//! Everything here is computed on this computer from the titles chosen on the
//! welcome page, the viewing history and the catalogs already loaded. Nothing is sent anywhere. The result is
//! deterministic for a given day and history, so rows do not reshuffle while
//! someone is browsing.

use std::collections::{HashMap, HashSet};

use lighthouse_core::{MediaId, MediaKind};
use serde::{Deserialize, Serialize};

/// Comparable facts about a title.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Traits {
    pub id: MediaId,
    pub kind: MediaKind,
    pub anime: bool,
    pub genres: Vec<String>,
    pub people: Vec<String>,
    pub directors: Vec<String>,
    pub country: Option<String>,
    /// What it is about, see [`crate::genres::themes`].
    #[serde(default)]
    pub themes: Vec<String>,
    pub year: Option<u16>,
    pub rating: Option<f32>,
    /// Best position in any catalog; 0 is the top.
    pub rank: u32,
}

/// One title the viewer interacted with.
#[derive(Debug, Clone)]
pub struct Signal {
    pub traits: Traits,
    /// Share watched, 0..=1, averaged over the episodes started.
    pub completion: f64,
    /// Movies count once; series count every episode started.
    pub plays: u32,
    pub days_ago: f64,
    pub saved: bool,
    pub dismissed: bool,
    /// Picked on the welcome page.
    pub chosen: bool,
}

/// Viewing that counts as much as all first choices together. From there on
/// what someone watches says more than what they once picked.
const SETTLED: f64 = 3.0;

/// How many liked titles others are compared with.
const LIKED: usize = 12;

/// Weight of a first choice, given everything watched since.
fn choice_weight(signals: &[Signal]) -> f64 {
    let watched: f64 = signals
        .iter()
        .filter(|signal| signal.plays > 0)
        .map(|signal| signal.weight().max(0.0))
        .sum();
    (0.9 / (1.0 + watched / SETTLED)).max(0.12)
}

impl Signal {
    /// With the weight of a first choice added.
    fn total_weight(&self, choice: f64) -> f64 {
        self.weight() + if self.chosen { choice } else { 0.0 }
    }

    /// How much watching and saving this title says about the viewer's taste.
    pub fn weight(&self) -> f64 {
        let mut weight = if self.plays == 0 {
            0.0
        } else if self.plays == 1 && self.completion < 0.08 {
            // Opened for a moment says nothing yet. Left alone after that, it
            // was not the right title.
            if self.days_ago > 2.0 {
                -0.35
            } else {
                0.0
            }
        } else if self.plays == 1 && self.completion < 0.3 && self.days_ago > 10.0 {
            -0.15
        } else {
            0.15 + 0.85 * self.completion + 0.22 * f64::from(self.plays - 1).ln_1p()
        };
        if self.dismissed {
            weight = weight.min(0.0) - 0.3;
        }
        let recency = (-self.days_ago.max(0.0) / 45.0).exp().max(0.18);
        weight *= recency;
        if self.saved {
            weight += 0.55;
        }
        weight
    }
}

/// How often each recommendation was shown without being opened.
pub type Fatigue = HashMap<String, u32>;

pub struct Picks {
    pub recommended: Vec<MediaId>,
    /// Rows of one kind of title, named after what their titles share.
    pub related: Vec<(String, Vec<MediaId>)>,
    /// Genre rows: the viewer's own, or a daily selection for a new viewer.
    pub genres: Vec<(String, Vec<MediaId>)>,
    /// Well rated titles from further down the catalogs.
    pub hidden: Vec<MediaId>,
    /// Match for every candidate, for the "Recommended" sort order.
    pub scores: HashMap<MediaId, f32>,
    /// Fit with the viewer's taste alone, 0..=1. Empty without any.
    pub relevance: HashMap<MediaId, f32>,
}

const ROW: usize = 40;
const RELATED_ROW: usize = 24;
const MIN_RELATED: usize = 6;
const ANCHOR_ROWS: usize = 2;
const GENRE_ROWS: usize = 3;
/// What is visible without scrolling a row. These places never repeat a
/// title that another row already shows there.
const FRONT: usize = 14;

#[derive(Default)]
struct Taste {
    genres: HashMap<String, f64>,
    people: HashMap<String, f64>,
    directors: HashMap<String, f64>,
    countries: HashMap<String, f64>,
    themes: HashMap<String, f64>,
    decades: HashMap<u16, f64>,
    series: f64,
    anime: f64,
    total: f64,
    /// The titles that said most, with their share of the strongest.
    liked: Vec<(f64, Traits)>,
}

fn normalized(mut weights: HashMap<String, f64>) -> HashMap<String, f64> {
    let top = weights
        .values()
        .fold(0.0_f64, |top, value| top.max(value.abs()));
    if top > 0.0 {
        weights.values_mut().for_each(|value| *value /= top);
    }
    weights
}

/// Rare genres identify taste better than ones on half of all titles.
fn genre_rarity(candidates: &[Traits]) -> HashMap<String, f64> {
    let mut counts: HashMap<String, f64> = HashMap::new();
    for title in candidates {
        for genre in &title.genres {
            *counts.entry(genre.clone()).or_default() += 1.0;
        }
    }
    let total = candidates.len().max(1) as f64;
    counts
        .into_iter()
        .map(|(genre, count)| (genre, (1.0 + total / count).ln()))
        .collect()
}

impl Taste {
    fn learn(signals: &[Signal], rarity: &HashMap<String, f64>) -> Self {
        let mut taste = Self::default();
        let choice = choice_weight(signals);
        for signal in signals {
            let weight = signal.total_weight(choice);
            let traits = &signal.traits;
            let share = 1.0 / (traits.genres.len().max(1) as f64).sqrt();
            for genre in &traits.genres {
                *taste.genres.entry(genre.clone()).or_default() +=
                    weight * share * rarity.get(genre).copied().unwrap_or(1.0);
            }
            for (index, person) in traits.people.iter().enumerate() {
                *taste.people.entry(person.clone()).or_default() += weight / (1.0 + index as f64);
            }
            for director in &traits.directors {
                *taste.directors.entry(director.clone()).or_default() += weight;
            }
            if let Some(country) = &traits.country {
                *taste.countries.entry(country.clone()).or_default() += weight;
            }
            for theme in &traits.themes {
                *taste.themes.entry(theme.clone()).or_default() += weight;
            }
            if let Some(year) = traits.year {
                *taste.decades.entry(year / 10).or_default() += weight.max(0.0);
            }
            if weight > 0.0 {
                taste.total += weight;
                if traits.kind == MediaKind::Series {
                    taste.series += weight;
                }
                if traits.anime {
                    taste.anime += weight;
                }
            }
        }
        taste.genres = normalized(taste.genres);
        taste.people = normalized(taste.people);
        taste.directors = normalized(taste.directors);
        taste.countries = normalized(taste.countries);
        taste.themes = normalized(taste.themes);
        let mut liked: Vec<(f64, &Signal)> = signals
            .iter()
            .map(|signal| (signal.total_weight(choice), signal))
            .filter(|(weight, _)| *weight > 0.1)
            .collect();
        liked.sort_by(|a, b| b.0.total_cmp(&a.0));
        let top = liked.first().map_or(1.0, |(weight, _)| *weight);
        taste.liked = liked
            .into_iter()
            .take(LIKED)
            .map(|(weight, signal)| (weight / top, signal.traits.clone()))
            .collect();
        taste
    }

    /// Fit with one of the liked titles. Averages alone would blend a thriller
    /// and a comedy into something nobody asked for.
    fn likeness(&self, title: &Traits, rarity: &HashMap<String, f64>) -> f64 {
        self.liked
            .iter()
            .map(|(share, liked)| share * similarity(liked, title, rarity))
            .fold(0.0, f64::max)
    }

    fn relevance(&self, title: &Traits, rarity: &HashMap<String, f64>) -> f64 {
        0.6 * self.profile(title) + 0.4 * self.likeness(title, rarity)
    }

    fn profile(&self, title: &Traits) -> f64 {
        let mean = |values: &[String], weights: &HashMap<String, f64>, keep: usize| {
            let mut found: Vec<f64> = values
                .iter()
                .map(|value| weights.get(value).copied().unwrap_or(0.0))
                .collect();
            found.sort_by(|a, b| b.total_cmp(a));
            found.truncate(keep);
            if found.is_empty() {
                0.0
            } else {
                found.iter().sum::<f64>() / found.len() as f64
            }
        };
        let share = |liked: f64, matches: bool| {
            let liked = liked / self.total.max(0.001);
            if matches {
                liked
            } else {
                1.0 - liked
            }
        };
        let country = title
            .country
            .as_ref()
            .and_then(|country| self.countries.get(country))
            .copied()
            .unwrap_or(0.0);
        let decade = |year: u16| self.decades.get(&year).copied().unwrap_or(0.0);
        // A neighbouring decade is close; one title from 1994 is not a rule.
        let era = title.year.map_or(0.0, |year| {
            let year = year / 10;
            (decade(year) + 0.5 * (decade(year - 1) + decade(year + 1))) / self.total.max(0.001)
        });
        let genres = if title.anime && title.genres.is_empty() {
            self.anime / self.total.max(0.001)
        } else {
            mean(&title.genres, &self.genres, 3)
        };
        0.42 * genres
            + 0.12 * mean(&title.themes, &self.themes, 2)
            + 0.14 * mean(&title.people, &self.people, 2)
            + 0.09 * mean(&title.directors, &self.directors, 1)
            + 0.05 * country
            + 0.05 * era.min(1.0)
            + 0.08 * share(self.series, title.kind == MediaKind::Series)
            + 0.10 * share(self.anime, title.anime)
    }
}

/// How alike two titles are, 0..=1.
pub fn similarity(a: &Traits, b: &Traits, rarity: &HashMap<String, f64>) -> f64 {
    let weight = |genre: &String| rarity.get(genre).copied().unwrap_or(1.0);
    let shared: f64 = a
        .genres
        .iter()
        .filter(|g| b.genres.contains(g))
        .map(weight)
        .sum();
    let all: f64 = a
        .genres
        .iter()
        .chain(b.genres.iter().filter(|g| !a.genres.contains(g)))
        .map(weight)
        .sum();
    let genres = if a.anime && b.anime && (a.genres.is_empty() || b.genres.is_empty()) {
        // Without genres, being anime is what is known.
        0.6
    } else if all > 0.0 {
        shared / all
    } else {
        0.0
    };
    let people = a
        .people
        .iter()
        .filter(|p| b.people.contains(p))
        .count()
        .min(2) as f64
        / 2.0;
    let director = a.directors.iter().any(|d| b.directors.contains(d));
    let era = match (a.year, b.year) {
        (Some(a), Some(b)) => 1.0 - (f64::from(a.abs_diff(b)) / 20.0).min(1.0),
        _ => 0.4,
    };
    let country = a.country.is_some() && a.country == b.country;
    let themes = a.themes.iter().filter(|t| b.themes.contains(t)).count();
    0.12 * themes.min(2) as f64 / 2.0
        + 0.56 * genres
        + 0.14 * people
        + 0.08 * f64::from(u8::from(director))
        + 0.08 * f64::from(u8::from(a.kind == b.kind))
        + 0.06 * f64::from(u8::from(a.anime == b.anime))
        + 0.05 * era
        + 0.03 * f64::from(u8::from(country))
}

fn popularity(title: &Traits) -> f64 {
    1.0 / (1.0 + f64::from(title.rank) / 14.0)
}

fn quality(title: &Traits) -> f64 {
    title.rating.map_or(0.45, |rating| {
        ((f64::from(rating) - 4.5) / 4.5).clamp(0.0, 1.0)
    })
}

fn freshness(title: &Traits, year: u16) -> f64 {
    title.year.map_or(0.2, |released| {
        1.0 - (f64::from(year.saturating_sub(released)) / 12.0).min(1.0)
    })
}

/// Stable per-day noise in 0..1, so equal titles rotate between days only.
fn daily_noise(id: &MediaId, day: u32) -> f64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64 ^ u64::from(day).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for byte in id.external_id.bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^= hash >> 29;
    (hash % 10_000) as f64 / 10_000.0
}

/// Pick in score order while keeping neighbours different from each other.
/// Every eighth place goes to a popular title outside the usual genres.
fn diversify(mut pool: Vec<(f64, &Traits)>, taste: Option<&Taste>, count: usize) -> Vec<MediaId> {
    pool.sort_by(|a, b| b.0.total_cmp(&a.0));
    pool.truncate(count * 8);
    let mut picked: Vec<&Traits> = Vec::new();
    while picked.len() < count && !pool.is_empty() {
        let explore = taste.is_some() && picked.len() % 8 == 7;
        let overlap = |title: &Traits| {
            picked
                .iter()
                .rev()
                .take(5)
                .enumerate()
                .map(|(distance, other)| {
                    let shared = title
                        .genres
                        .iter()
                        .filter(|g| other.genres.contains(g))
                        .count();
                    let same =
                        shared as f64 / title.genres.len().max(other.genres.len()).max(1) as f64;
                    same / (1.0 + distance as f64)
                })
                .sum::<f64>()
        };
        let index = pool
            .iter()
            .enumerate()
            .map(|(index, (score, title))| {
                let value = match taste {
                    Some(taste) if explore => {
                        let known = title
                            .genres
                            .iter()
                            .filter_map(|genre| taste.genres.get(genre))
                            .fold(0.0_f64, |top, value| top.max(*value));
                        popularity(title) + quality(title) - known
                    }
                    _ => score - 0.09 * overlap(title),
                };
                (index, value)
            })
            .max_by(|a, b| a.1.total_cmp(&b.1).then(b.0.cmp(&a.0)))
            .map_or(0, |(index, _)| index);
        picked.push(pool.remove(index).1);
    }
    picked.into_iter().map(|title| title.id.clone()).collect()
}

pub fn recommend(
    candidates: &[Traits],
    signals: &[Signal],
    fatigue: &Fatigue,
    year: u16,
    day: u32,
) -> Picks {
    let rarity = genre_rarity(candidates);
    let choice = choice_weight(signals);
    let personal = signals
        .iter()
        .any(|signal| signal.total_weight(choice) > 0.05);
    let taste = personal.then(|| Taste::learn(signals, &rarity));
    // Anything started belongs in Continue Watching or History, not here.
    let known: HashSet<&MediaId> = signals.iter().map(|signal| &signal.traits.id).collect();
    let scored: Vec<(f64, &Traits)> = candidates
        .iter()
        .map(|title| {
            let general =
                0.55 * popularity(title) + 0.30 * quality(title) + 0.15 * freshness(title, year);
            let score = match &taste {
                Some(taste) => 0.6 * taste.relevance(title, &rarity) + 0.42 * general,
                None => general,
            };
            (score + 0.04 * daily_noise(&title.id, day), title)
        })
        .collect();
    let scores = scored
        .iter()
        .map(|(score, title)| (title.id.clone(), *score as f32))
        .collect();
    let relevance = taste
        .as_ref()
        .map(|taste| relevance_scale(taste, candidates, &rarity))
        .unwrap_or_default();

    // Rotate daily between the strongest recent titles.
    let mut anchors: Vec<&Signal> = signals
        .iter()
        .filter(|signal| {
            (signal.plays > 0 || signal.chosen)
                && signal.total_weight(choice) > 0.2
                && !signal.traits.genres.is_empty()
        })
        .collect();
    anchors.sort_by(|a, b| {
        b.total_weight(choice)
            .total_cmp(&a.total_weight(choice))
            .then_with(|| a.traits.id.external_id.cmp(&b.traits.id.external_id))
    });
    anchors.truncate(4);
    if !anchors.is_empty() {
        let shift = day as usize % anchors.len();
        anchors.rotate_left(shift);
    }
    let mut used: HashSet<MediaId> = known.iter().map(|id| (*id).clone()).collect();
    let mut because: Vec<(String, Vec<MediaId>)> = Vec::new();
    for anchor in anchors {
        if because.len() == ANCHOR_ROWS {
            break;
        }
        let name = subject(&anchor.traits);
        if because.iter().any(|(other, _)| *other == name) {
            continue;
        }
        let related = related_to(&anchor.traits, &scored, &used, &rarity);
        if related.len() >= MIN_RELATED {
            used.extend(related.iter().take(FRONT).cloned());
            because.push((name, related));
        }
    }

    let related: HashSet<&MediaId> = because.iter().flat_map(|(_, ids)| ids).collect();
    let pool = scored
        .iter()
        .filter(|(_, title)| !known.contains(&title.id) && !related.contains(&title.id))
        .map(|(score, title)| {
            let ignored = fatigue.get(&title.id.to_string()).copied().unwrap_or(0);
            // A few days on Home without interest is an answer too.
            let penalty = 0.05 * f64::from(ignored.saturating_sub(2)).min(5.0);
            (score - penalty, *title)
        })
        .collect();
    let recommended = diversify(pool, taste.as_ref(), ROW);
    used.extend(recommended.iter().take(FRONT).cloned());

    let mut genres = Vec::new();
    for genre in genre_choices(candidates, taste.as_ref(), day) {
        if genres.len() == GENRE_ROWS {
            break;
        }
        let pool: Vec<(f64, &Traits)> = scored
            .iter()
            .filter(|(_, title)| title.genres.contains(&genre) && !used.contains(&title.id))
            .map(|(score, title)| {
                // The genre has to describe the title, not just be listed.
                let place = title.genres.iter().position(|name| *name == genre);
                (score - 0.03 * place.unwrap_or(0).min(4) as f64, *title)
            })
            .collect();
        if pool.len() < FRONT {
            continue;
        }
        let row = diversify(pool, None, RELATED_ROW);
        used.extend(row.iter().take(FRONT).cloned());
        genres.push((genre, row));
    }

    let mut hidden: Vec<(f64, &Traits)> = scored
        .iter()
        .filter(|(_, title)| {
            title.rank >= 12
                && title.rating.is_some_and(|rating| rating >= 7.3)
                && !used.contains(&title.id)
        })
        .map(|(score, title)| (0.6 * quality(title) + 0.4 * score, *title))
        .collect();
    hidden.sort_by(|a, b| b.0.total_cmp(&a.0));
    let hidden = diversify(hidden, None, RELATED_ROW);
    Picks {
        recommended,
        related: because,
        genres,
        hidden,
        scores,
        relevance,
    }
}

/// Raw relevance has no fixed range, so it is spread over this catalog's.
fn relevance_scale(
    taste: &Taste,
    candidates: &[Traits],
    rarity: &HashMap<String, f64>,
) -> HashMap<MediaId, f32> {
    let raw: Vec<f64> = candidates
        .iter()
        .map(|t| taste.relevance(t, rarity))
        .collect();
    let low = raw.iter().copied().fold(f64::INFINITY, f64::min);
    let high = raw.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let range = (high - low).max(0.001);
    candidates
        .iter()
        .zip(raw)
        .map(|(title, value)| (title.id.clone(), ((value - low) / range) as f32))
        .collect()
}

/// A name for titles like this one, as a shop would label the shelf.
fn subject(title: &Traits) -> String {
    let genres: Vec<&str> = title.genres.iter().take(2).map(String::as_str).collect();
    genres.join(" & ")
}

/// One Home row, before it finds its place.
pub struct Row<'a> {
    pub id: &'a str,
    /// Identity and fit of each title, in the row's own order.
    pub titles: Vec<(&'a str, f32)>,
}

/// Where rows stand for a viewer nothing is known about.
const PLACES: [&str; 20] = [
    "recommended",
    "trending",
    "related-0",
    "nfx",
    "genre-0",
    "movies",
    "series",
    "recent",
    "hbm",
    "related-1",
    "genre-1",
    "waiting",
    "dnp",
    "anime",
    "hidden",
    "amp",
    "genre-2",
    "atp",
    "other",
    "upcoming",
];
/// How many titles of a row are visible without scrolling it.
const VISIBLE: usize = 8;

/// The order of the rows, and of the titles within each. A row moves by how
/// well its first titles fit, a title by how well it fits itself. Both only
/// move a limited distance, so a chart stays a chart and nobody is shut in.
pub fn arrange(rows: &[Row], day: u32) -> Vec<(usize, Vec<usize>)> {
    let placed: Vec<(f64, f64, usize, Vec<usize>)> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let reach = match row.id {
                // Already in the viewer's order, or in the order of dates.
                "recommended" | "waiting" | "recent" | "upcoming" => 0.0,
                id if id.starts_with("related-") || id.starts_with("genre-") => 0.0,
                "movies" | "series" | "anime" | "hidden" => 26.0,
                _ => 14.0,
            };
            let mut titles: Vec<usize> = (0..row.titles.len()).collect();
            let value = |at: usize| at as f64 - reach * f64::from(row.titles[at].1);
            titles.sort_by(|a, b| value(*a).total_cmp(&value(*b)).then(a.cmp(b)));

            let place = PLACES
                .iter()
                .position(|id| *id == row.id)
                .or_else(|| PLACES.iter().position(|id| *id == "other"))
                .unwrap_or_default();
            let front = titles.iter().take(VISIBLE);
            let fit = front.map(|at| f64::from(row.titles[*at].1)).sum::<f64>()
                / titles.len().clamp(1, VISIBLE) as f64;
            (place as f64, fit, index, titles)
        })
        .collect();
    // The best row moves the full distance, however narrow the taste.
    let best = placed.iter().fold(0.001_f64, |best, row| best.max(row.1));
    let mut placed: Vec<(f64, usize, Vec<usize>)> = placed
        .into_iter()
        .map(|(place, fit, index, titles)| {
            let place = match rows[index].id {
                "recommended" => f64::NEG_INFINITY,
                "upcoming" => f64::INFINITY,
                id => {
                    let turn = MediaId::new("row", id).map_or(0.0, |id| daily_noise(&id, day));
                    place - 9.0 * fit / best + 1.5 * turn
                }
            };
            (place, index, titles)
        })
        .collect();
    placed.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));

    // A title at the front of one row steps back in the mixed rows below it.
    let mut front: HashSet<&str> = HashSet::new();
    placed
        .into_iter()
        .map(|(_, index, titles)| {
            let row = &rows[index];
            let mixed = matches!(
                row.id,
                "recommended" | "movies" | "series" | "anime" | "recent" | "hidden"
            ) || row.id.starts_with("related-")
                || row.id.starts_with("genre-");
            let titles = if mixed {
                let (seen, new): (Vec<usize>, Vec<usize>) = titles
                    .into_iter()
                    .partition(|at| front.contains(row.titles[*at].0));
                new.into_iter().chain(seen).collect()
            } else {
                titles
            };
            front.extend(titles.iter().take(VISIBLE).map(|at| row.titles[*at].0));
            (index, titles)
        })
        .collect()
}

/// Titles for the top of Home: well known, fitting, and different from each
/// other, with one place for something outside the usual taste.
pub fn feature(
    candidates: &[&Traits],
    relevance: &HashMap<MediaId, f32>,
    day: u32,
    count: usize,
) -> Vec<MediaId> {
    let score = |title: &Traits| {
        0.45 * relevance
            .get(&title.id)
            .map_or(0.5, |value| f64::from(*value))
            + 0.35 * popularity(title)
            + 0.12 * quality(title)
            + 0.14 * daily_noise(&title.id, day)
    };
    let mut pool: Vec<(f64, &Traits)> = candidates.iter().map(|t| (score(t), *t)).collect();
    let mut picked = diversify(pool.clone(), None, count);
    if relevance.is_empty() || picked.len() < count {
        return picked;
    }
    pool.retain(|(_, title)| {
        !picked.contains(&title.id) && relevance.get(&title.id).is_some_and(|fit| *fit < 0.45)
    });
    pool.sort_by(|a, b| {
        let value = |title: &Traits| popularity(title) + quality(title);
        value(b.1).total_cmp(&value(a.1))
    });
    if let Some((_, title)) = pool.first() {
        picked[count - 1] = title.id.clone();
    }
    picked
}

/// Movies, shows and anime most people know, across genres. They only lead the
/// welcome page; a title still has to be in one of the viewer's catalogs.
const FAMOUS: &[&str] = &[
    "the godfather",
    "the dark knight",
    "pulp fiction",
    "forrest gump",
    "inception",
    "interstellar",
    "the matrix",
    "fight club",
    "goodfellas",
    "titanic",
    "gladiator",
    "jurassic park",
    "jaws",
    "alien",
    "back to the future",
    "the shining",
    "se7en",
    "the silence of the lambs",
    "the lion king",
    "toy story",
    "shrek",
    "finding nemo",
    "spider-man: into the spider-verse",
    "the avengers",
    "avengers: endgame",
    "black panther",
    "iron man",
    "joker",
    "mad max: fury road",
    "john wick",
    "die hard",
    "top gun: maverick",
    "dune",
    "dune: part two",
    "avatar",
    "blade runner 2049",
    "arrival",
    "get out",
    "it",
    "the conjuring",
    "a quiet place",
    "la la land",
    "the notebook",
    "pride & prejudice",
    "parasite",
    "whiplash",
    "the social network",
    "the wolf of wall street",
    "oppenheimer",
    "barbie",
    "knives out",
    "the grand budapest hotel",
    "superbad",
    "mean girls",
    "harry potter and the sorcerer's stone",
    "pirates of the caribbean: the curse of the black pearl",
    "the lord of the rings: the fellowship of the ring",
    "star wars: episode iv - a new hope",
    "breaking bad",
    "game of thrones",
    "stranger things",
    "the office",
    "friends",
    "the sopranos",
    "the wire",
    "chernobyl",
    "succession",
    "the last of us",
    "true detective",
    "sherlock",
    "black mirror",
    "peaky blinders",
    "better call saul",
    "the crown",
    "squid game",
    "wednesday",
    "the boys",
    "the mandalorian",
    "arcane",
    "the bear",
    "severance",
    "ted lasso",
    "house of the dragon",
    "money heist",
    "narcos",
    "dexter",
    "lost",
    "the walking dead",
    "the simpsons",
    "rick and morty",
    "avatar: the last airbender",
    "planet earth",
    "attack on titan",
    "death note",
    "one piece",
    "naruto",
    "fullmetal alchemist: brotherhood",
    "demon slayer: kimetsu no yaiba",
    "jujutsu kaisen",
    "one punch man",
    "spirited away",
    "your name.",
    "kimi no na wa.",
    "my hero academia",
    "boku no hero academia",
    "cowboy bebop",
    "hunter x hunter",
    "hunter x hunter (2011)",
    "steins;gate",
    "frieren: beyond journey's end",
    "sousou no frieren",
    "chainsaw man",
    "spy x family",
    "tokyo ghoul",
    "sword art online",
    "neon genesis evangelion",
    "vinland saga",
    "haikyuu!!",
    "mob psycho 100",
    "bleach",
    "dragon ball z",
    "princess mononoke",
    "sen to chihiro no kamikakushi",
];

pub fn is_famous(title: &str) -> bool {
    FAMOUS.contains(&title.trim().to_lowercase().as_str())
}

/// Titles for the welcome page: what everyone knows next to what is new,
/// spread over movies, shows, anime and their genres.
pub fn welcome(
    candidates: &[Traits],
    famous: &HashSet<MediaId>,
    year: u16,
    count: usize,
) -> Vec<MediaId> {
    let score = |title: &Traits| {
        let age = title
            .year
            .map_or(0.0, |released| f64::from(year.saturating_sub(released)));
        let iconic = if age >= 3.0 && title.rating.is_some_and(|rating| rating >= 8.0) {
            0.5
        } else {
            0.0
        };
        let known = if famous.contains(&title.id) { 1.2 } else { 0.0 };
        0.6 * popularity(title) + 0.5 * quality(title) + iconic + known
    };
    let part = |keep: &dyn Fn(&Traits) -> bool, count: usize| {
        let pool = candidates
            .iter()
            // Anime catalogs often leave the genres out.
            .filter(|title| (title.anime || !title.genres.is_empty()) && keep(title))
            .map(|title| (score(title), title))
            .collect();
        diversify(pool, None, count)
    };
    let share = count / 7;
    let mut parts = [
        part(
            &|t| !t.anime && t.kind == MediaKind::Movie,
            count - 4 * share,
        ),
        part(&|t| !t.anime && t.kind == MediaKind::Series, 2 * share),
        part(&|t| t.anime, 2 * share),
    ]
    .map(Vec::into_iter);
    let mut mixed = Vec::new();
    // Movies come twice as often as shows and anime.
    'all: loop {
        let before = mixed.len();
        for index in [0, 1, 0, 2] {
            mixed.extend(parts[index].next());
            if mixed.len() >= count {
                break 'all;
            }
        }
        if mixed.len() == before {
            break;
        }
    }
    mixed
}

/// Titles like `anchor`, best first.
fn related_to(
    anchor: &Traits,
    scored: &[(f64, &Traits)],
    excluded: &HashSet<MediaId>,
    rarity: &HashMap<String, f64>,
) -> Vec<MediaId> {
    let mut related: Vec<(f64, &Traits)> = scored
        .iter()
        .filter(|(_, title)| title.id != anchor.id && !excluded.contains(&title.id))
        .filter_map(|(score, title)| {
            let alike = similarity(anchor, title, rarity);
            (alike > 0.42).then_some((alike + 0.18 * score, *title))
        })
        .collect();
    related.sort_by(|a, b| b.0.total_cmp(&a.0));
    related
        .into_iter()
        .take(RELATED_ROW)
        .map(|(_, title)| title.id.clone())
        .collect()
}

/// More like one title, for its details page.
pub fn similar(anchor: &Traits, candidates: &[Traits], count: usize) -> Vec<MediaId> {
    let rarity = genre_rarity(candidates);
    let scored: Vec<(f64, &Traits)> = candidates
        .iter()
        .map(|title| (0.5 * popularity(title) + 0.5 * quality(title), title))
        .collect();
    let mut related = related_to(anchor, &scored, &HashSet::new(), &rarity);
    related.truncate(count);
    related
}

/// Genres worth a row today, most fitting first. The strongest one stays;
/// the others take turns, so Home changes from day to day.
fn genre_choices(candidates: &[Traits], taste: Option<&Taste>, day: u32) -> Vec<String> {
    let mut counts: HashMap<&str, f64> = HashMap::new();
    for title in candidates {
        for genre in &title.genres {
            *counts.entry(genre).or_default() += 1.0;
        }
    }
    let mut ranked: Vec<(f64, &str)> = counts
        .into_iter()
        .filter(|(_, count)| *count >= FRONT as f64)
        .filter_map(|(genre, count)| match taste {
            Some(taste) => taste
                .genres
                .get(genre)
                .filter(|weight| **weight > 0.15)
                .map(|weight| (*weight, genre)),
            None => Some((count, genre)),
        })
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(b.1)));
    ranked.truncate(if taste.is_some() { 6 } else { 10 });
    let mut genres: Vec<String> = ranked.into_iter().map(|(_, g)| g.to_owned()).collect();
    let fixed = usize::from(taste.is_some()).min(genres.len());
    let turning = &mut genres[fixed..];
    if !turning.is_empty() {
        let shift = (day as usize * (GENRE_ROWS - fixed)) % turning.len();
        turning.rotate_left(shift);
    }
    genres
}

#[cfg(test)]
mod tests {
    use super::*;

    fn title(id: usize, genres: &[&str], rank: u32) -> Traits {
        Traits {
            id: MediaId::new("imdb", format!("tt{id:07}")).unwrap(),
            kind: MediaKind::Movie,
            anime: false,
            genres: genres.iter().map(|genre| (*genre).to_owned()).collect(),
            people: Vec::new(),
            directors: Vec::new(),
            country: None,
            themes: Vec::new(),
            year: Some(2024),
            rating: Some(7.0),
            rank,
        }
    }

    fn watched(traits: Traits, completion: f64, days_ago: f64) -> Signal {
        Signal {
            traits,
            completion,
            plays: 1,
            days_ago,
            saved: false,
            dismissed: false,
            chosen: false,
        }
    }

    fn chosen(traits: Traits) -> Signal {
        Signal {
            plays: 0,
            chosen: true,
            ..watched(traits, 0.0, 0.0)
        }
    }

    fn catalog() -> Vec<Traits> {
        catalog_of(120)
    }

    fn catalog_of(size: usize) -> Vec<Traits> {
        (0..size)
            .map(|index| {
                let genres: &[&str] = match index % 4 {
                    0 => &["Horror", "Thriller"],
                    1 => &["Comedy", "Romance"],
                    2 => &["Documentary"],
                    _ => &["Drama", "Crime"],
                };
                title(index, genres, index as u32)
            })
            .collect()
    }

    #[test]
    fn history_shapes_the_row_without_filling_it_with_one_genre() {
        let catalog = catalog();
        let signals = [
            watched(title(900, &["Horror", "Thriller"], 0), 1.0, 1.0),
            watched(catalog[4].clone(), 0.9, 2.0),
        ];
        let picks = recommend(&catalog, &signals, &Fatigue::new(), 2026, 10);
        assert!(!picks.relevance.is_empty());
        assert!(!picks.recommended.contains(&catalog[4].id));
        let (anchor, related) = picks.related.first().expect("related titles");
        assert_eq!(anchor, "Horror & Thriller");
        let genre = |id: &MediaId| &catalog.iter().find(|t| &t.id == id).unwrap().genres[0];
        assert!(related.iter().take(6).all(|id| genre(id) == "Horror"));
        assert!(related.iter().all(|id| !picks.recommended.contains(id)));
        let first: HashSet<_> = picks.recommended.iter().take(16).map(genre).collect();
        assert!(first.len() >= 2, "exploration is missing");
    }

    #[test]
    fn the_row_is_stable_within_a_day() {
        let catalog = catalog();
        let signals = [watched(title(900, &["Comedy"], 0), 1.0, 1.0)];
        let first = recommend(&catalog, &signals, &Fatigue::new(), 2026, 10);
        let again = recommend(&catalog, &signals, &Fatigue::new(), 2026, 10);
        assert_eq!(first.recommended, again.recommended);
    }

    #[test]
    fn a_new_viewer_gets_varied_popular_titles() {
        let picks = recommend(&catalog(), &[], &Fatigue::new(), 2026, 10);
        assert!(picks.relevance.is_empty() && picks.related.is_empty());
        assert_eq!(picks.recommended.len(), ROW);
        let catalog = catalog();
        let genres: HashSet<_> = picks
            .recommended
            .iter()
            .take(8)
            .map(|id| catalog.iter().find(|t| &t.id == id).unwrap().genres[0].clone())
            .collect();
        assert!(genres.len() >= 3);
    }

    #[test]
    fn rows_do_not_repeat_titles_at_their_start_and_genres_take_turns() {
        let catalog = catalog_of(480);
        let signals = [
            watched(title(900, &["Horror", "Thriller"], 0), 1.0, 1.0),
            watched(title(901, &["Comedy", "Romance"], 0), 1.0, 3.0),
        ];
        for signals in [&signals[..], &[]] {
            let picks = recommend(&catalog, signals, &Fatigue::new(), 2026, 10);
            assert!(!picks.genres.is_empty());
            let mut seen = HashSet::new();
            let rows = picks
                .related
                .iter()
                .chain(&picks.genres)
                .map(|(_, ids)| ids);
            for id in rows
                .chain([&picks.recommended])
                .flat_map(|ids| ids.iter().take(FRONT))
            {
                assert!(seen.insert(id.clone()), "{id} appears twice");
            }
        }
        let names = |day| {
            let picks = recommend(&catalog, &[], &Fatigue::new(), 2026, day);
            picks
                .genres
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>()
        };
        assert_ne!(names(10), names(11));
    }

    #[test]
    fn similar_titles_share_the_subject_and_leave_out_the_title_itself() {
        let catalog = catalog();
        let related = similar(&catalog[0], &catalog, 12);
        assert_eq!(related.len(), 12);
        assert!(!related.contains(&catalog[0].id));
        assert!(related.iter().all(|id| {
            let title = catalog.iter().find(|title| &title.id == id).unwrap();
            title.genres[0] == "Horror"
        }));
    }

    fn genre_share(ids: &[MediaId], genre: &str, catalog: &[Traits]) -> usize {
        ids.iter()
            .take(16)
            .filter(|id| {
                let title = catalog.iter().find(|title| title.id == **id).unwrap();
                title.genres[0] == genre
            })
            .count()
    }

    #[test]
    fn first_choices_shape_home_until_viewing_says_otherwise() {
        let catalog = catalog_of(480);
        let picked = [
            chosen(title(900, &["Horror", "Thriller"], 0)),
            chosen(title(901, &["Horror"], 0)),
        ];
        let start = recommend(&catalog, &picked, &Fatigue::new(), 2026, 10);
        assert!(genre_share(&start.recommended, "Horror", &catalog) >= 6);

        let mut later = picked.to_vec();
        for id in 910..918 {
            later.push(watched(title(id, &["Comedy", "Romance"], 0), 1.0, 1.0));
        }
        assert!(choice_weight(&later) < choice_weight(&picked) / 3.0);
        let after = recommend(&catalog, &later, &Fatigue::new(), 2026, 10);
        assert!(
            genre_share(&after.recommended, "Comedy", &catalog)
                > genre_share(&after.recommended, "Horror", &catalog)
        );
    }

    #[test]
    fn anime_without_genres_still_reaches_someone_who_picked_anime() {
        let mut catalog = catalog_of(240);
        for title in catalog.iter_mut().step_by(4) {
            title.anime = true;
            title.genres.clear();
        }
        let mut liked = title(900, &[], 0);
        liked.anime = true;
        let picks = recommend(&catalog, &[chosen(liked)], &Fatigue::new(), 2026, 10);
        let anime = picks
            .recommended
            .iter()
            .take(16)
            .filter(|id| catalog.iter().any(|title| title.id == **id && title.anime));
        assert!(anime.count() >= 8);
    }

    #[test]
    fn opening_a_title_for_a_moment_is_not_liking_it() {
        let signals = [watched(title(900, &["Horror"], 0), 0.03, 0.1)];
        assert_eq!(signals[0].weight(), 0.0);
        let picks = recommend(&catalog(), &signals, &Fatigue::new(), 2026, 10);
        assert!(picks.relevance.is_empty());
    }

    #[test]
    fn rows_and_titles_move_towards_the_viewer_within_limits() {
        let names: Vec<String> = (0..240).map(|index| format!("t{index}")).collect();
        let row = |id, from: usize, fit: fn(usize) -> f32| Row {
            id,
            titles: (0..40)
                .map(|at| (names[from + at].as_str(), fit(at)))
                .collect(),
        };
        let rows = [
            row("trending", 0, |at| f32::from(at == 10)),
            row("nfx", 40, |_| 0.1),
            row("atp", 80, |_| 0.95),
            row("upcoming", 120, |_| 1.0),
            row("recommended", 160, |_| 0.0),
        ];
        let order = arrange(&rows, 10);
        let ids: Vec<&str> = order.iter().map(|(index, _)| rows[*index].id).collect();
        assert_eq!((ids[0], ids[4]), ("recommended", "upcoming"));
        // The best title reaches the front of the chart; the rest keep theirs.
        let trending = &order.iter().find(|(index, _)| *index == 0).unwrap().1;
        assert_eq!(trending[..4], [10, 0, 1, 2]);

        let plain = [row("nfx", 40, |_| 0.0), row("hidden", 80, |_| 0.0)];
        assert_eq!(arrange(&plain, 10)[0].0, 0);
        let liked = [row("nfx", 40, |_| 0.0), row("hidden", 80, |_| 1.0)];
        let place = |rows: &[Row]| arrange(rows, 10)[0].0;
        assert_eq!(place(&liked), 0, "eleven places are out of reach");
        let near = [row("nfx", 40, |_| 0.0), row("genre-1", 80, |_| 1.0)];
        assert_eq!(place(&near), 1);
    }

    #[test]
    fn a_mixed_row_does_not_start_with_titles_from_the_row_above() {
        let names: Vec<String> = (0..60).map(|index| format!("t{index}")).collect();
        let row = |id| Row {
            id,
            titles: names.iter().map(|name| (name.as_str(), 0.0)).collect(),
        };
        let order = arrange(&[row("trending"), row("movies")], 3);
        let movies = &order.iter().find(|(index, _)| *index == 1).unwrap().1;
        assert_eq!(movies[0], VISIBLE);
        assert_eq!(movies.len(), names.len());
    }

    #[test]
    fn the_top_of_home_keeps_a_place_for_something_else() {
        let catalog = catalog();
        let signals = [chosen(title(900, &["Horror", "Thriller"], 0))];
        let picks = recommend(&catalog, &signals, &Fatigue::new(), 2026, 10);
        let pool: Vec<&Traits> = catalog.iter().take(40).collect();
        let top = feature(&pool, &picks.relevance, 10, 5);
        assert_eq!(top.len(), 5);
        assert!(genre_share(&top, "Horror", &catalog) >= 1);
        assert!(genre_share(&top[4..], "Horror", &catalog) == 0);
    }

    #[test]
    fn the_welcome_page_mixes_kinds_and_genres() {
        let mut catalog = catalog_of(240);
        for (index, title) in catalog.iter_mut().enumerate() {
            if index % 3 == 1 {
                title.kind = MediaKind::Series;
            }
            title.anime = index % 6 == 1;
        }
        let ids = welcome(&catalog, &HashSet::new(), 2026, 42);
        assert_eq!(ids.len(), 42);
        let first: Vec<&Traits> = ids[..12]
            .iter()
            .map(|id| catalog.iter().find(|title| title.id == *id).unwrap())
            .collect();
        assert!(first.iter().any(|title| title.anime));
        assert!(first.iter().any(|title| title.kind == MediaKind::Movie));
        let genres: HashSet<&String> = first.iter().map(|title| &title.genres[0]).collect();
        assert!(genres.len() >= 3);
    }

    #[test]
    fn abandoned_and_dismissed_titles_do_not_attract_more_of_the_same() {
        assert!(watched(title(1, &["Drama"], 0), 0.02, 9.0).weight() < 0.0);
        let mut dismissed = watched(title(1, &["Drama"], 0), 0.5, 1.0);
        dismissed.dismissed = true;
        assert!(dismissed.weight() < 0.0);
        assert!(watched(title(1, &["Drama"], 0), 0.9, 1.0).weight() > 0.8);
    }

    #[test]
    fn ignored_recommendations_make_room_for_others() {
        let catalog = catalog();
        let signals = [watched(title(900, &["Horror"], 0), 1.0, 1.0)];
        let first = recommend(&catalog, &signals, &Fatigue::new(), 2026, 10);
        let tired = first
            .recommended
            .iter()
            .take(3)
            .map(|id| (id.to_string(), 8))
            .collect();
        let next = recommend(&catalog, &signals, &tired, 2026, 10);
        assert_ne!(first.recommended[..3], next.recommended[..3]);
    }
}
