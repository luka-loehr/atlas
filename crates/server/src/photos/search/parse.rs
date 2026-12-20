//! Reading a search: which words name someone, somewhere, some time, and
//! which are left to describe what the photo shows.
//!
//!   "alex and sam"            two people: photos with both
//!   "alex and rex"            a person and a pet
//!   "alex in spain"           a person and a country
//!   "sam summer 2024"         a person and a season of a year
//!   "videos of rex"           a pet, videos only
//!   "alex at the beach"       a person, ranked by how much it looks like a beach
//!   "timetable"               nothing named: the text in images and the look
//!
//! Names are matched longest first ("Anna Maria" before "Anna"), case and
//! accents ignored; a first name finds the person whose name starts with it
//! (the most photographed one if several do). "me", "ich" and "mich" are the
//! owner. Words joining the parts ("and", "with", "in", "und", "mit", ...)
//! are dropped.

use chrono::NaiveDate;

use super::dates::{When, date};

/// A person or pet that can be named.
pub struct Person {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub photos: i64,
    pub me: bool,
}

/// A name of a place, and every place it covers (a country covers all of
/// its places).
pub struct PlaceName {
    pub name: String,
    pub places: Vec<i64>,
}

pub struct Album {
    pub id: i64,
    pub title: String,
}

/// Everything a search can name.
#[derive(Default)]
pub struct Lexicon {
    pub people: Vec<Person>,
    pub places: Vec<PlaceName>,
    pub albums: Vec<Album>,
}

#[derive(Debug, Default, PartialEq)]
pub struct Parsed {
    /// people and pets that must all be in a photo: (id, name, kind)
    pub people: Vec<(i64, String, String)>,
    /// place names, each a set of places, any of which will do: (name, ids)
    pub places: Vec<(String, Vec<i64>)>,
    pub albums: Vec<(i64, String)>,
    pub when: Option<When>,
    pub videos: bool,
    /// what is left: the look, and text in the image
    pub text: Option<String>,
}

impl Parsed {
    pub fn has_filters(&self) -> bool {
        !self.people.is_empty()
            || !self.places.is_empty()
            || !self.albums.is_empty()
            || self.when.is_some()
            || self.videos
    }
}

const JOINERS: &[&str] = &[
    "and", "und", "&", "+", "with", "mit", "in", "im", "at", "am", "an", "on", "auf", "of", "von",
    "the", "a", "der", "die", "das", "den", "dem", "ein", "eine", "from", "aus", "bei", "beim",
    "during", "while", "together", "zusammen", "photos", "photo", "pictures", "picture", "pics",
    "pic", "images", "image", "fotos", "foto", "bilder", "bild", "all", "alle",
];
const ME: &[&str] = &["me", "myself", "ich", "mich", "mir"];
const VIDEOS: &[&str] = &["video", "videos", "clip", "clips", "film", "filme"];
/// Common everyday EN/DE search words that must never be stolen by prefix
/// matching against a person's name (e.g. "car" -> "Carla", "auto" -> "Aurelia").
const PREFIX_STOP: &[&str] = &[
    "auto", "bar", "baum", "berg", "blue", "book", "bus", "car", "cat", "city", "dark", "dog",
    "essen", "fire", "food", "gold", "good", "hand", "haus", "head", "herbst", "home", "house",
    "hund", "katze", "licht", "long", "love", "man", "meer", "moon", "nacht", "park", "pet",
    "rain", "regen", "road", "rock", "room", "rose", "sand", "schnee", "sea", "ship", "shoe",
    "shop", "snow", "sommer", "song", "sonne", "stadt", "star", "strand", "sun", "time", "town",
    "tree", "wald", "walk", "wall", "warm", "wash", "wasser", "wave", "wind", "wine", "winter",
    "wood", "work",
];

/// Lowercase, accents and German umlauts folded, punctuation as spaces.
pub fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.to_lowercase().chars() {
        match c {
            'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' => out.push('a'),
            'é' | 'è' | 'ê' | 'ë' => out.push('e'),
            'í' | 'ì' | 'î' | 'ï' | 'ı' => out.push('i'),
            'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' => out.push('o'),
            'ú' | 'ù' | 'û' | 'ü' => out.push('u'),
            'ß' => out.push_str("ss"),
            'č' | 'ć' | 'ç' => out.push('c'),
            'š' | 'ş' => out.push('s'),
            'ž' => out.push('z'),
            'đ' => out.push('d'),
            'ğ' => out.push('g'),
            'ñ' | 'ń' => out.push('n'),
            'ł' => out.push('l'),
            'ý' | 'ÿ' => out.push('y'),
            c if c.is_alphanumeric() || c == '&' || c == '+' => out.push(c),
            _ => out.push(' '),
        }
    }
    out
}

/// Normalize German umlaut transliterations (`ae`/`oe`/`ue` -> `a`/`o`/`u`)
/// so "Boehm", "Bohm", and "Böhm" all compare equal.
fn fold_digraphs(word: &str) -> String {
    word.replace("ae", "a")
        .replace("oe", "o")
        .replace("ue", "u")
}

pub(super) fn tok_eq(a: &str, b: &str) -> bool {
    a == b || fold_digraphs(a) == fold_digraphs(b)
}

fn tok_starts_with(word: &str, prefix: &str) -> bool {
    word.starts_with(prefix) || fold_digraphs(word).starts_with(&fold_digraphs(prefix))
}

fn span_eq(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| tok_eq(x, y))
}

/// Split raw query into lowercase tokens preserving umlauts/`ß` for OCR and
/// semantic embeddings, aligned 1:1 with [`words`].
fn raw_words(text: &str) -> Vec<String> {
    let mut out = String::with_capacity(text.len());
    for c in text.to_lowercase().chars() {
        if c.is_alphanumeric() || c == '&' || c == '+' {
            out.push(c);
        } else {
            out.push(' ');
        }
    }
    out.split_whitespace().map(str::to_string).collect()
}

pub(super) fn words(text: &str) -> Vec<String> {
    fold(text).split_whitespace().map(str::to_string).collect()
}

pub(super) fn person_matches_token(person_name: &str, token: &str) -> bool {
    if token.chars().count() < 2 || JOINERS.contains(&token) {
        return false;
    }
    words(person_name).iter().any(|w| tok_starts_with(w, token))
}

pub fn parse(query: &str, lexicon: &Lexicon, today: NaiveDate) -> Parsed {
    let raw_tokens = raw_words(query);
    let tokens: Vec<String> = raw_tokens.iter().map(|t| fold(t)).collect();
    let mut parsed = Parsed::default();
    // what each token became: false while unclaimed
    let mut claimed = vec![false; tokens.len()];

    // Pass 1: exact names, first+last (skipping middle names), leading-word
    // matches ("Alex" -> "Alex Böhm"), places and albums — longest spans first.
    let person_names: Vec<(Vec<String>, usize)> = lexicon
        .people
        .iter()
        .enumerate()
        .map(|(i, p)| (words(&p.name), i))
        .filter(|(w, _)| !w.is_empty())
        .collect();
    let place_words: Vec<(Vec<String>, usize)> = lexicon
        .places
        .iter()
        .enumerate()
        .map(|(i, p)| (words(&p.name), i))
        .filter(|(w, _)| !w.is_empty())
        .collect();
    let album_words: Vec<(Vec<String>, usize)> = lexicon
        .albums
        .iter()
        .enumerate()
        .map(|(i, a)| (words(&a.title), i))
        .filter(|(w, _)| !w.is_empty())
        .collect();
    for len in (1..=4).rev() {
        let mut at = 0;
        while at + len <= tokens.len() {
            if claimed[at..at + len].iter().any(|c| *c) {
                at += 1;
                continue;
            }
            let span = &tokens[at..at + len];
            if let Some(person) = find_person(span, &person_names, lexicon) {
                if !parsed.people.iter().any(|(id, _, _)| *id == person.id) {
                    parsed
                        .people
                        .push((person.id, person.name.clone(), person.kind.clone()));
                }
            } else if let Some((_, pi)) = place_words.iter().find(|(w, _)| span_eq(w, span)) {
                let place = &lexicon.places[*pi];
                if !parsed.places.iter().any(|(name, _)| *name == place.name) {
                    parsed
                        .places
                        .push((place.name.clone(), place.places.clone()));
                }
            } else if let Some((_, ai)) = album_words
                .iter()
                .find(|(w, _)| span_eq(w, span) && !is_common(span))
            {
                let album = &lexicon.albums[*ai];
                parsed.albums.push((album.id, album.title.clone()));
            } else {
                at += 1;
                continue;
            }
            claimed[at..at + len].iter_mut().for_each(|c| *c = true);
            at += len;
        }
    }

    // Pass 2: the owner, dates, videos
    let mut i = 0;
    while i < tokens.len() {
        if claimed[i] {
            i += 1;
            continue;
        }
        let t = tokens[i].as_str();
        if ME.contains(&t) {
            if let Some(me) = lexicon.people.iter().find(|p| p.me)
                && !parsed.people.iter().any(|(id, _, _)| *id == me.id)
            {
                parsed
                    .people
                    .push((me.id, me.name.clone(), me.kind.clone()));
            }
            claimed[i] = true;
        } else if VIDEOS.contains(&t) {
            parsed.videos = true;
            claimed[i] = true;
        } else if parsed.when.is_none()
            && let Some((when, used)) = date(&tokens[i..], today)
        {
            parsed.when = Some(when);
            claimed[i..i + used].iter_mut().for_each(|c| *c = true);
            i += used;
            continue;
        }
        i += 1;
    }

    // Pass 3: surname, middle-name, and half-name prefix matches on remaining
    // unclaimed tokens (after places, albums, dates, and videos had first dibs).
    for (idx, token) in tokens.iter().enumerate() {
        if claimed[idx] || token.chars().count() < 3 || JOINERS.contains(&token.as_str()) {
            continue;
        }
        if let Some(person) = find_person_partial(token, &person_names, lexicon) {
            if !parsed.people.iter().any(|(id, _, _)| *id == person.id) {
                parsed
                    .people
                    .push((person.id, person.name.clone(), person.kind.clone()));
            }
            claimed[idx] = true;
        }
    }

    // the rest describes the photo; preserve original umlauts/ß for OCR & CLIP
    let rest: Vec<(&str, &str)> = raw_tokens
        .iter()
        .zip(&tokens)
        .zip(&claimed)
        .filter(|(_, c)| !**c)
        .map(|((raw, folded), _)| (raw.as_str(), folded.as_str()))
        .collect();
    let start = rest.iter().position(|(_, f)| !JOINERS.contains(f));
    let end = rest.iter().rposition(|(_, f)| !JOINERS.contains(f));
    if let (Some(start), Some(end)) = (start, end) {
        let text: Vec<&str> = rest[start..=end]
            .iter()
            .filter(|(_, f)| !JOINERS.contains(f))
            .map(|(raw, _)| *raw)
            .collect();
        if !text.is_empty() {
            parsed.text = Some(text.join(" "));
        }
    }
    parsed
}

/// Words too common to be taken as an album's name on their own.
fn is_common(span: &[String]) -> bool {
    span.len() == 1 && (JOINERS.contains(&span[0].as_str()) || span[0].len() < 3)
}

fn find_person<'a>(
    span: &[String],
    names: &[(Vec<String>, usize)],
    lexicon: &'a Lexicon,
) -> Option<&'a Person> {
    // 1. Exact full name (prefer most photographed if duplicates ever exist)
    if let Some(p) = names
        .iter()
        .filter(|(w, _)| span_eq(w, span))
        .map(|(_, i)| &lexicon.people[*i])
        .max_by_key(|p| (p.photos, p.me))
    {
        return Some(p);
    }
    if span.len() == 1 && span[0].chars().count() < 2 {
        return None;
    }
    // 2. First + last name skipping middle names ("Clara Weber" -> "Clara Johanna Lena Weber").
    // Restricted to 2-word spans so "Clara Alex Weber" never swallows "Alex".
    if span.len() == 2
        && let Some(p) = names
            .iter()
            .filter(|(w, _)| {
                w.len() > 2 && tok_eq(&w[0], &span[0]) && tok_eq(w.last().unwrap(), &span[1])
            })
            .map(|(_, i)| &lexicon.people[*i])
            .max_by_key(|p| (p.photos, p.me))
    {
        return Some(p);
    }
    // 3. First name (or leading words of a longer name, e.g. "Alex" -> "Alex Böhm")
    names
        .iter()
        .filter(|(w, _)| w.len() > span.len() && span_eq(&w[..span.len()], span))
        .map(|(_, i)| &lexicon.people[*i])
        .max_by_key(|p| (p.photos, p.me))
}

fn find_person_partial<'a>(
    token: &str,
    names: &[(Vec<String>, usize)],
    lexicon: &'a Lexicon,
) -> Option<&'a Person> {
    let t_chars = token.chars().count();
    // 1. Exact surname or middle-name word ("Kraft" -> "Florian Kraft", "Bohm" -> "Alex Böhm")
    if let Some(p) = names
        .iter()
        .filter(|(w, _)| w.len() > 1 && w[1..].iter().any(|part| tok_eq(part, token)))
        .map(|(_, i)| &lexicon.people[*i])
        .max_by_key(|p| (p.photos, p.me))
    {
        return Some(p);
    }
    if t_chars < 4 || PREFIX_STOP.contains(&token) {
        return None;
    }
    // 2. Half-name / prefix of first name ("Flor" -> "Florian Kraft") requiring >= 4 chars
    // and at least half of the word length to avoid hijacking semantic queries.
    if let Some(p) = names
        .iter()
        .filter(|(w, _)| tok_starts_with(&w[0], token) && t_chars * 2 >= w[0].chars().count())
        .map(|(_, i)| &lexicon.people[*i])
        .max_by_key(|p| (p.photos, p.me))
    {
        return Some(p);
    }
    // 3. Half-name / prefix of surname (>= 4 chars and >= half of the word length)
    names
        .iter()
        .filter(|(w, _)| {
            w.len() > 1
                && w[1..]
                    .iter()
                    .any(|part| tok_starts_with(part, token) && t_chars * 2 >= part.chars().count())
        })
        .map(|(_, i)| &lexicon.people[*i])
        .max_by_key(|p| (p.photos, p.me))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lexicon() -> Lexicon {
        let p = |id, name: &str, kind: &str, photos, me| Person {
            id,
            name: name.into(),
            kind: kind.into(),
            photos,
            me,
        };
        Lexicon {
            people: vec![
                p(1, "Alex", "person", 3000, true),
                p(2, "Sam Weber", "person", 120, false),
                p(3, "Rex", "dog", 300, false),
                p(4, "Anna Maria", "person", 40, false),
                p(5, "Anna", "person", 10, false),
                p(6, "Sam Klein", "person", 5, false),
            ],
            places: vec![
                PlaceName {
                    name: "Spain".into(),
                    places: vec![10, 11],
                },
                PlaceName {
                    name: "Spanien".into(),
                    places: vec![10, 11],
                },
                PlaceName {
                    name: "Port Vela".into(),
                    places: vec![11],
                },
                PlaceName {
                    name: "Lyon".into(),
                    places: vec![20],
                },
            ],
            albums: vec![Album {
                id: 7,
                title: "Canyon Rafting".into(),
            }],
        }
    }

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, 7).unwrap()
    }

    fn ids(p: &Parsed) -> Vec<i64> {
        p.people.iter().map(|(id, _, _)| *id).collect()
    }

    #[test]
    fn two_people() {
        let p = parse("alex and sam", &lexicon(), today());
        assert_eq!(ids(&p), vec![1, 2]); // the Sam with more photos
        assert_eq!(p.text, None);
        assert!(p.has_filters());
    }

    #[test]
    fn a_person_and_a_pet() {
        let p = parse("Alex und Rex", &lexicon(), today());
        assert_eq!(ids(&p), vec![1, 3]);
        assert_eq!(p.people[1].2, "dog");
    }

    #[test]
    fn a_person_in_a_country_and_a_town() {
        let p = parse("alex in spain", &lexicon(), today());
        assert_eq!(ids(&p), vec![1]);
        assert_eq!(p.places, vec![("Spain".to_string(), vec![10, 11])]);
        let p = parse("me in port vela", &lexicon(), today());
        assert_eq!(ids(&p), vec![1]);
        assert_eq!(p.places[0].1, vec![11]);
    }

    #[test]
    fn full_names_win_over_first_names() {
        let p = parse("anna maria", &lexicon(), today());
        assert_eq!(ids(&p), vec![4]);
        let p = parse("sam klein", &lexicon(), today());
        assert_eq!(ids(&p), vec![6]);
        let p = parse("anna", &lexicon(), today());
        assert_eq!(ids(&p), vec![5]);
    }

    #[test]
    fn seasons_months_and_years() {
        let p = parse("sam summer 2024", &lexicon(), today());
        assert_eq!(ids(&p), vec![2]);
        assert_eq!(
            p.when,
            Some(When::Range {
                from: NaiveDate::from_ymd_opt(2024, 6, 1).unwrap(),
                to: NaiveDate::from_ymd_opt(2024, 9, 1).unwrap(),
                label: "Summer 2024".into()
            })
        );
        let p = parse("winter 2023", &lexicon(), today());
        assert!(
            matches!(p.when, Some(When::Range { to, .. }) if to == NaiveDate::from_ymd_opt(2024, 3, 1).unwrap())
        );
        let p = parse("alex im august", &lexicon(), today());
        assert_eq!(
            p.when,
            Some(When::Months {
                months: vec![8],
                label: "August".into()
            })
        );
        let p = parse("letztes jahr", &lexicon(), today());
        assert_eq!(p.when.as_ref().map(When::label), Some("2025"));
        // today() is in the test's year; last summer is the latest one over
        let p = parse(
            "alex last summer",
            &lexicon(),
            NaiveDate::from_ymd_opt(2026, 11, 7).unwrap(),
        );
        assert_eq!(ids(&p), vec![1]);
        assert_eq!(p.when.as_ref().map(When::label), Some("Summer 2026"));
        assert_eq!(p.text, None);
        let p = parse(
            "last summer",
            &lexicon(),
            NaiveDate::from_ymd_opt(2026, 7, 10).unwrap(),
        );
        assert_eq!(p.when.as_ref().map(When::label), Some("Summer 2025"));
        let p = parse(
            "letzten winter",
            &lexicon(),
            NaiveDate::from_ymd_opt(2026, 11, 7).unwrap(),
        );
        assert!(
            matches!(p.when, Some(When::Range { from, .. }) if from == NaiveDate::from_ymd_opt(2025, 12, 1).unwrap())
        );
        let p = parse(
            "this august",
            &lexicon(),
            NaiveDate::from_ymd_opt(2026, 11, 7).unwrap(),
        );
        assert_eq!(p.when.as_ref().map(When::label), Some("August 2026"));
    }

    #[test]
    fn videos_and_what_is_left() {
        let p = parse("videos of rex", &lexicon(), today());
        assert!(p.videos);
        assert_eq!(ids(&p), vec![3]);
        assert_eq!(p.text, None);
        let p = parse("alex and sam at the beach", &lexicon(), today());
        assert_eq!(ids(&p), vec![1, 2]);
        assert_eq!(p.text.as_deref(), Some("beach"));
        let p = parse("sunset over the sea", &lexicon(), today());
        assert!(!p.has_filters());
        assert_eq!(p.text.as_deref(), Some("sunset over sea"));
    }

    #[test]
    fn albums_by_their_title() {
        let p = parse("canyon rafting", &lexicon(), today());
        assert_eq!(p.albums, vec![(7, "Canyon Rafting".to_string())]);
    }

    #[test]
    fn a_word_that_names_nothing_stays_text() {
        let p = parse("timetable", &lexicon(), today());
        assert!(!p.has_filters());
        assert_eq!(p.text.as_deref(), Some("timetable"));
    }

    #[test]
    fn half_names_umlauts_and_multi_person_combos() {
        let p = |id, name: &str, photos, me| Person {
            id,
            name: name.into(),
            kind: "person".into(),
            photos,
            me,
        };
        let lex = Lexicon {
            people: vec![
                p(25, "Alex Böhm", 6346, true),
                p(84, "Maya Böhm", 1795, false),
                p(148, "Clara Johanna Lena Weber", 291, false),
                p(195, "Florian Kraft", 854, false),
                p(125, "Anne Baßler", 40, false),
            ],
            places: vec![PlaceName {
                name: "Spain".into(),
                places: vec![10],
            }],
            albums: vec![],
        };

        // First name alone matches full name
        assert_eq!(ids(&parse("Alex", &lex, today())), vec![25]);
        assert_eq!(ids(&parse("Maya", &lex, today())), vec![84]);

        // Two first names without connector match BOTH people, not one fake name
        let both = parse("Alex Maya", &lex, today());
        assert_eq!(ids(&both), vec![25, 84]);
        assert_eq!(both.text, None);

        // Full name + first name matches both without duplicating
        let full_plus_first = parse("Alex Böhm Maya", &lex, today());
        assert_eq!(ids(&full_plus_first), vec![25, 84]);
        assert_eq!(full_plus_first.text, None);

        // Umlauts and digraph transliterations (Böhm / Bohm / Boehm / Bassler)
        assert_eq!(ids(&parse("Alex Bohm", &lex, today())), vec![25]);
        assert_eq!(ids(&parse("Alex Boehm", &lex, today())), vec![25]);
        assert_eq!(ids(&parse("Anne Bassler", &lex, today())), vec![125]);

        // Half-names / prefixes + multi-person combo + semantic text
        let partial = parse("Alex Flor beach", &lex, today());
        assert_eq!(ids(&partial), vec![25, 195]);
        assert_eq!(partial.text.as_deref(), Some("beach"));

        // Surname-only and first+last skipping middle names
        assert_eq!(ids(&parse("Kraft", &lex, today())), vec![195]);
        assert_eq!(ids(&parse("Clara Weber", &lex, today())), vec![148]);
        assert_eq!(ids(&parse("Lena", &lex, today())), vec![148]);

        // Places are never stolen by partial person matching
        let in_place = parse("Alex in Spain", &lex, today());
        assert_eq!(ids(&in_place), vec![25]);
        assert_eq!(in_place.places.len(), 1);

        // Common semantic words are NOT stolen as person prefixes ("car" != Clara)
        let car = parse("car on the street", &lex, today());
        assert!(car.people.is_empty());
        assert_eq!(car.text.as_deref(), Some("car street"));

        // Middle-name skipping does NOT swallow an unrelated person in the middle
        let clara_alex = parse("Clara Alex Weber", &lex, today());
        assert_eq!(ids(&clara_alex), vec![148, 25]);

        // German umlauts/ß are preserved in parsed.text for OCR & semantic embeddings
        let ocr = parse("Alex Bäckerei Straße", &lex, today());
        assert_eq!(ids(&ocr), vec![25]);
        assert_eq!(ocr.text.as_deref(), Some("bäckerei straße"));

        // Austrian German "Jänner" still parses as January after umlaut folding
        let jan = parse("Jänner 2025", &lex, today());
        assert!(jan.when.is_some());
    }
}
