//! One spelling per genre, whichever catalog a title came from.

/// Canonical genres for a raw catalog label. Combined television labels
/// ("Sci-Fi & Fantasy") become separate genres; format tags that are not
/// genres are dropped.
fn canonical(raw: &str) -> Vec<String> {
    let key = raw.trim().to_lowercase();
    let known: &[&str] = match key.as_str() {
        "sci-fi" | "scifi" | "sci fi" | "science fiction" | "science-fiction" => {
            &["Science Fiction"]
        }
        "sci-fi & fantasy" | "science fiction & fantasy" => &["Science Fiction", "Fantasy"],
        "action & adventure" => &["Action", "Adventure"],
        "war & politics" | "military" => &["War"],
        "reality-tv" | "reality tv" | "reality" => &["Reality"],
        "game-show" | "game show" => &["Game Show"],
        "talk-show" | "talk show" | "talk" => &["Talk Show"],
        "sport" | "sports" => &["Sports"],
        "kids" | "children" | "kids & family" | "family" => &["Family"],
        "music" | "musical" | "music & musical" => &["Music"],
        "history" | "historical" => &["History"],
        "biography" | "biopic" => &["Biography"],
        "suspense" | "thriller" => &["Thriller"],
        "documentary" | "documentaries" => &["Documentary"],
        "romance" | "romantic" => &["Romance"],
        "super power" | "superpower" => &["Super Power"],
        "short" | "shorts" | "tv movie" | "anime" | "anime influenced" | "doujinshi" | "news"
        | "adult" | "dementia" | "game" | "ecchi" | "harem" | "hentai" => &[],
        _ => {
            let valid = (3..=24).contains(&key.chars().count())
                && !key.chars().any(|c| c.is_ascii_digit() || c.is_control());
            return if valid {
                vec![title_case(&key)]
            } else {
                Vec::new()
            };
        }
    };
    known.iter().map(|name| (*name).to_owned()).collect()
}

fn title_case(text: &str) -> String {
    text.split(' ')
        .map(|word| {
            let mut letters = word.chars();
            match letters.next() {
                Some(first) if !matches!(word, "of" | "and" | "the") => {
                    first.to_uppercase().collect::<String>() + letters.as_str()
                }
                _ => word.to_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Subjects that genres do not name, and words that give them away.
const THEMES: &[(&str, &[&str])] = &[
    (
        "space",
        &[
            "space",
            "galaxy",
            "galactic",
            "planet",
            "astronaut",
            "astronauts",
            "alien",
            "aliens",
            "mars",
        ],
    ),
    (
        "time",
        &[
            "time travel",
            "time loop",
            "timeline",
            "parallel world",
            "multiverse",
        ],
    ),
    (
        "dystopia",
        &[
            "dystopian",
            "apocalypse",
            "apocalyptic",
            "post-apocalyptic",
            "wasteland",
            "survivors",
        ],
    ),
    (
        "machines",
        &[
            "robot",
            "robots",
            "android",
            "cyborg",
            "artificial intelligence",
            "mecha",
            "virtual reality",
        ],
    ),
    (
        "undead",
        &["zombie", "zombies", "vampire", "vampires", "undead"],
    ),
    (
        "haunting",
        &[
            "haunted",
            "ghost",
            "ghosts",
            "demon",
            "demons",
            "possessed",
            "supernatural",
            "curse",
            "cursed",
        ],
    ),
    (
        "magic",
        &[
            "magic", "magical", "wizard", "wizards", "witch", "witches", "sorcerer", "dragon",
            "dragons",
        ],
    ),
    (
        "heroes",
        &[
            "superhero",
            "superheroes",
            "superpowers",
            "powers",
            "vigilante",
        ],
    ),
    (
        "heist",
        &["heist", "robbery", "thief", "thieves", "con artist"],
    ),
    (
        "investigation",
        &[
            "detective",
            "investigation",
            "investigates",
            "murder",
            "serial killer",
            "fbi",
        ],
    ),
    (
        "underworld",
        &[
            "mafia",
            "mob",
            "cartel",
            "gang",
            "gangster",
            "yakuza",
            "drug lord",
        ],
    ),
    (
        "spies",
        &[
            "spy",
            "spies",
            "cia",
            "mi6",
            "secret agent",
            "assassin",
            "assassins",
        ],
    ),
    ("court", &["lawyer", "attorney", "trial", "courtroom"]),
    (
        "medicine",
        &["doctor", "doctors", "hospital", "surgeon", "nurse"],
    ),
    (
        "war",
        &["war", "soldier", "soldiers", "army", "battlefield"],
    ),
    (
        "royalty",
        &[
            "king", "queen", "prince", "princess", "throne", "kingdom", "empire",
        ],
    ),
    (
        "samurai",
        &["samurai", "ninja", "swordsman", "martial arts", "kung fu"],
    ),
    (
        "school",
        &[
            "high school",
            "school",
            "college",
            "university",
            "students",
            "classmates",
        ],
    ),
    (
        "sport",
        &[
            "football",
            "basketball",
            "baseball",
            "boxing",
            "boxer",
            "racing",
            "tournament",
            "athlete",
            "volleyball",
        ],
    ),
    ("music", &["band", "singer", "musician", "concert"]),
    ("journey", &["road trip", "journey", "quest", "expedition"]),
    (
        "sea",
        &[
            "ocean",
            "island",
            "pirate",
            "pirates",
            "shipwreck",
            "submarine",
        ],
    ),
    ("revenge", &["revenge", "vengeance", "avenge"]),
    (
        "family",
        &[
            "father", "mother", "daughter", "son", "siblings", "sisters", "brothers",
        ],
    ),
    (
        "love",
        &["love", "lovers", "romance", "marriage", "wedding"],
    ),
    (
        "true story",
        &["true story", "real-life", "based on the life"],
    ),
    (
        "creatures",
        &[
            "monster",
            "monsters",
            "creature",
            "creatures",
            "dinosaur",
            "dinosaurs",
            "shark",
        ],
    ),
    ("prison", &["prison", "prisoner", "inmates"]),
];

/// What a title is about, read from its own description.
pub fn themes(description: &str) -> Vec<String> {
    let mut text = String::with_capacity(description.len() + 2);
    text.push(' ');
    for c in description.chars().flat_map(char::to_lowercase) {
        text.push(if c.is_alphanumeric() || c == '-' {
            c
        } else {
            ' '
        });
    }
    text.push(' ');
    THEMES
        .iter()
        .filter(|(_, words)| words.iter().any(|word| text.contains(&format!(" {word} "))))
        .map(|(name, _)| (*name).to_owned())
        .take(4)
        .collect()
}

pub fn normalize<'a>(raw: impl IntoIterator<Item = &'a String>) -> Vec<String> {
    let mut genres = Vec::new();
    for genre in raw.into_iter().flat_map(|raw| canonical(raw)) {
        if !genres.contains(&genre) {
            genres.push(genre);
        }
    }
    genres
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_from_different_catalogs_share_one_spelling() {
        let raw = [
            "Sci-Fi & Fantasy",
            "Science Fiction",
            "Action & Adventure",
            "Action",
            "Short",
            "2026",
            "Reality-TV",
            "slice of life",
        ]
        .map(str::to_owned);
        assert_eq!(
            normalize(&raw),
            [
                "Science Fiction",
                "Fantasy",
                "Action",
                "Adventure",
                "Reality",
                "Slice of Life"
            ]
        );
    }

    #[test]
    fn themes_are_whole_words() {
        assert_eq!(super::themes("A retired SPY, hunted at sea."), ["spies"]);
        assert_eq!(super::themes("Warm and spying."), Vec::<String>::new());
        assert_eq!(
            super::themes("Students stuck in a time loop"),
            ["time", "school"]
        );
    }
}
