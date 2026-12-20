//! Grounded multi-hop memory & reasoning query API (`GET/POST /v1/photos/ask`).
//!
//! Answers natural-language questions strictly from real Postgres facts with
//! zero hallucination by traversing all library signals in parallel:
//!   - faces, persons, and `person_connections` (`co_appears_with` affinity)
//!   - `life_events` (trips/chapters matching people, places, dates, or text)
//!   - `edges` (`mentions`, `taken_at`, `in_event`, `near_duplicate`)
//!   - `asset_text` (OCR snippets) and `asset_transcripts` (speech snippets +
//!     exact `timestamp_s` from `segments` JSONB)
//!   - optional `asset_captions` (detected dynamically via `to_regclass`)

use std::collections::{HashMap, HashSet};

use atlas_common::models::TranscriptSegment;
use axum::Json;
use axum::extract::{Query, State};
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::VISIBLE;
use crate::graph::{REL_IN_EVENT, REL_MENTIONS, REL_NEAR_DUPLICATE};
use crate::{ApiResult, App, AppState, util};

const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 100;
const MAX_SIGNAL_ROWS: i64 = 200;
const MAX_RELATED_PEOPLE: i64 = 10;
const MAX_RELATED_EVENTS: i64 = 8;

/// Query parameters for `GET /v1/photos/ask`.
#[derive(Debug, Deserialize)]
pub struct AskQuery {
    #[serde(default)]
    pub q: String,
    pub limit: Option<usize>,
}

/// JSON request body for `POST /v1/photos/ask`.
#[derive(Debug, Deserialize)]
pub struct AskRequest {
    #[serde(alias = "q", default)]
    pub query: String,
    pub limit: Option<usize>,
}

/// Grounded multi-hop answer response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AskResponse {
    pub query: String,
    pub answer: String,
    pub total_matches: usize,
    pub citations: Vec<AskCitation>,
    pub related_people: Vec<AskRelatedPerson>,
    pub related_events: Vec<AskRelatedEvent>,
}

/// One cited photo or video supporting the grounded answer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AskCitation {
    pub asset_id: String,
    pub media_type: String,
    pub taken_at: Option<DateTime<Utc>>,
    pub place: Option<String>,
    pub people: Vec<String>,
    pub reasons: Vec<String>,
    pub snippet: Option<String>,
    pub timestamp_s: Option<f64>,
    pub score: f32,
}

/// Co-appearing person surfaced from `person_connections`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AskRelatedPerson {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub shared_assets: i32,
    pub shared_events: i32,
    pub first_seen: Option<DateTime<Utc>>,
    pub last_seen: Option<DateTime<Utc>>,
    pub top_places: Vec<String>,
    pub score: f32,
}

/// Life event / chapter surfaced from `life_events`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AskRelatedEvent {
    pub id: String,
    pub title: String,
    pub start_at: DateTime<Utc>,
    pub end_at: DateTime<Utc>,
    pub place: Option<String>,
    pub asset_count: i32,
    pub people: Vec<String>,
    pub summary: String,
    pub cover_asset_id: Option<String>,
}

/// `GET /v1/photos/ask?q=...&limit=...`
pub async fn ask_get(
    State(app): State<AppState>,
    Query(params): Query<AskQuery>,
) -> ApiResult<Json<AskResponse>> {
    let resp = run_ask(&app, &params.q, params.limit).await?;
    Ok(Json(resp))
}

/// `POST /v1/photos/ask`
pub async fn ask_post(
    State(app): State<AppState>,
    Json(req): Json<AskRequest>,
) -> ApiResult<Json<AskResponse>> {
    let resp = run_ask(&app, &req.query, req.limit).await?;
    Ok(Json(resp))
}

// ---------------------------------------------------------------------------
// Lexicon & Natural-Language Question Parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct LexiconPerson {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub photos: i64,
    pub me: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct LexiconPlace {
    pub name: String,
    pub places: Vec<i64>,
}

#[derive(Debug, Clone)]
pub(crate) struct LexiconAlbum {
    pub id: i64,
    pub title: String,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct AskLexicon {
    pub people: Vec<LexiconPerson>,
    pub places: Vec<LexiconPlace>,
    pub albums: Vec<LexiconAlbum>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AskWhen {
    Range {
        from: NaiveDate,
        to: NaiveDate,
        label: String,
    },
    Months {
        months: Vec<u32>,
        label: String,
    },
}

impl AskWhen {
    pub fn label(&self) -> &str {
        match self {
            AskWhen::Range { label, .. } | AskWhen::Months { label, .. } => label,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum QuestionIntent {
    Who,
    Where,
    When,
    Count,
    Spoken,
    #[default]
    General,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ParsedQuestion {
    pub intent: QuestionIntent,
    pub people: Vec<(i64, String, String)>,
    pub places: Vec<(String, Vec<i64>)>,
    pub albums: Vec<(i64, String)>,
    pub when: Option<AskWhen>,
    pub media_type: Option<String>,
    pub text: Option<String>,
}

const JOINERS: &[&str] = &[
    "and", "und", "&", "+", "with", "mit", "in", "im", "at", "am", "an", "on", "auf", "of", "von",
    "the", "a", "an", "der", "die", "das", "den", "dem", "ein", "eine", "einen", "einem", "from",
    "aus", "bei", "beim", "during", "while", "together", "zusammen", "photos", "photo", "pictures",
    "picture", "pics", "pic", "images", "image", "fotos", "foto", "bilder", "bild", "all", "alle",
    "to", "for", "fur", "about", "uber", "zu", "zum", "zur", "by",
];

const QUESTION_STOPWORDS: &[&str] = &[
    "who",
    "where",
    "when",
    "what",
    "which",
    "how",
    "many",
    "much",
    "did",
    "do",
    "does",
    "was",
    "were",
    "is",
    "are",
    "been",
    "have",
    "has",
    "had",
    "can",
    "could",
    "would",
    "show",
    "find",
    "tell",
    "give",
    "list",
    "see",
    "seen",
    "appear",
    "appears",
    "appeared",
    "visit",
    "visited",
    "go",
    "went",
    "trip",
    "trips",
    "say",
    "said",
    "talk",
    "talked",
    "mention",
    "mentioned",
    "there",
    "any",
    "wer",
    "wo",
    "wann",
    "wie",
    "viele",
    "welche",
    "welcher",
    "welches",
    "zeig",
    "zeige",
    "finde",
    "sag",
    "sagte",
    "gesagt",
    "war",
    "waren",
    "ist",
    "sind",
    "habe",
    "haben",
    "hat",
    "hatte",
    "bin",
    "gibt",
    "es",
    "wir",
    "we",
    "i",
    "my",
    "mein",
    "meine",
    "meinen",
];

const ME_TOKENS: &[&str] = &["me", "myself", "ich", "mich", "mir"];
const VIDEO_TOKENS: &[&str] = &["video", "videos", "clip", "clips", "film", "filme"];
const PHOTO_TOKENS: &[&str] = &["still", "stills", "snapshot", "snapshots"];

const PREFIX_STOP: &[&str] = &[
    "auto", "bar", "baum", "berg", "blue", "book", "bus", "car", "cat", "city", "dark", "dog",
    "essen", "fire", "food", "gold", "good", "hand", "haus", "head", "herbst", "home", "house",
    "hund", "katze", "licht", "long", "love", "man", "meer", "moon", "nacht", "park", "pet",
    "rain", "regen", "road", "rock", "room", "rose", "sand", "schnee", "sea", "ship", "shoe",
    "shop", "snow", "sommer", "song", "sonne", "stadt", "star", "strand", "sun", "time", "town",
    "tree", "wald", "walk", "wall", "warm", "wash", "wasser", "wave", "wind", "wine", "winter",
    "wood", "work",
];

const MONTHS: [(&[&str], u32); 12] = [
    (&["january", "januar", "jan", "janner"], 1),
    (&["february", "februar", "feb"], 2),
    (&["march", "marz", "mar"], 3),
    (&["april", "apr"], 4),
    (&["may", "mai"], 5),
    (&["june", "juni", "jun"], 6),
    (&["july", "juli", "jul"], 7),
    (&["august", "aug"], 8),
    (&["september", "sept", "sep"], 9),
    (&["october", "oktober", "oct", "okt"], 10),
    (&["november", "nov"], 11),
    (&["december", "dezember", "dec", "dez"], 12),
];

const COUNTRIES: &[(&str, &[&str])] = &[
    ("AT", &["österreich", "austria"]),
    ("AU", &["australien", "australia"]),
    ("BE", &["belgien", "belgium"]),
    ("BG", &["bulgarien", "bulgaria"]),
    ("BR", &["brasilien", "brazil"]),
    ("CA", &["kanada", "canada"]),
    ("CH", &["schweiz", "switzerland"]),
    ("CN", &["china"]),
    ("CY", &["zypern", "cyprus"]),
    ("CZ", &["tschechien", "czechia", "czech republic"]),
    ("DE", &["deutschland", "germany"]),
    ("DK", &["dänemark", "denmark"]),
    ("EG", &["ägypten", "egypt"]),
    ("ES", &["spanien", "spain"]),
    ("FI", &["finnland", "finland"]),
    ("FR", &["frankreich", "france"]),
    (
        "GB",
        &[
            "großbritannien",
            "england",
            "vereinigtes königreich",
            "united kingdom",
            "uk",
            "schottland",
            "scotland",
        ],
    ),
    ("GR", &["griechenland", "greece"]),
    ("HR", &["kroatien", "croatia"]),
    ("HU", &["ungarn", "hungary"]),
    ("IE", &["irland", "ireland"]),
    ("IN", &["indien", "india"]),
    ("IS", &["island", "iceland"]),
    ("IT", &["italien", "italy"]),
    ("JP", &["japan"]),
    ("LI", &["liechtenstein"]),
    ("LU", &["luxemburg", "luxembourg"]),
    ("MA", &["marokko", "morocco"]),
    ("MT", &["malta"]),
    ("MX", &["mexiko", "mexico"]),
    ("NL", &["niederlande", "holland", "netherlands"]),
    ("NO", &["norwegen", "norway"]),
    ("PL", &["polen", "poland"]),
    ("PT", &["portugal"]),
    ("RO", &["rumänien", "romania"]),
    ("RS", &["serbien", "serbia"]),
    ("SE", &["schweden", "sweden"]),
    ("SI", &["slowenien", "slovenia"]),
    ("SK", &["slowakei", "slovakia"]),
    ("TH", &["thailand"]),
    ("TR", &["türkei", "turkey", "türkiye"]),
    (
        "US",
        &[
            "usa",
            "vereinigte staaten",
            "united states",
            "amerika",
            "america",
        ],
    ),
];

pub(crate) fn fold(text: &str) -> String {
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

fn fold_digraphs(word: &str) -> String {
    word.replace("ae", "a")
        .replace("oe", "o")
        .replace("ue", "u")
}

fn tok_eq(a: &str, b: &str) -> bool {
    a == b || fold_digraphs(a) == fold_digraphs(b)
}

fn tok_starts_with(word: &str, prefix: &str) -> bool {
    word.starts_with(prefix) || fold_digraphs(word).starts_with(&fold_digraphs(prefix))
}

fn span_eq(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| tok_eq(x, y))
}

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

fn folded_words(text: &str) -> Vec<String> {
    fold(text).split_whitespace().map(str::to_string).collect()
}

fn detect_intent(tokens: &[String]) -> QuestionIntent {
    let has = |w: &str| tokens.iter().any(|t| t == w);
    if has("say")
        || has("said")
        || has("talk")
        || has("talked")
        || has("mention")
        || has("mentioned")
        || has("sagte")
        || has("gesagt")
        || has("gesprochen")
    {
        return QuestionIntent::Spoken;
    }
    if (has("how") && has("many")) || (has("wie") && has("viele")) {
        return QuestionIntent::Count;
    }
    match tokens.first().map(String::as_str) {
        Some("who" | "wer") => QuestionIntent::Who,
        Some("where" | "wo") => QuestionIntent::Where,
        Some("when" | "wann") => QuestionIntent::When,
        _ => QuestionIntent::General,
    }
}

fn parse_date(tokens: &[String], today: NaiveDate) -> Option<(AskWhen, usize)> {
    let year = |t: &str| t.parse::<i32>().ok().filter(|y| (1900..=2100).contains(y));
    let first = tokens.first()?.as_str();
    let next_year = tokens.get(1).and_then(|t| year(t));
    let ymd = |y: i32, m: u32| NaiveDate::from_ymd_opt(y, m, 1);
    let range = |from: NaiveDate, to: NaiveDate, label: String| AskWhen::Range { from, to, label };

    if let Some(y) = year(first) {
        return Some((range(ymd(y, 1)?, ymd(y + 1, 1)?, y.to_string()), 1));
    }
    if let Some(&(_, m)) = MONTHS.iter().find(|(names, _)| names.contains(&first)) {
        let label = |y: Option<i32>| {
            let name = month_name(m);
            y.map_or(name.to_string(), |y| format!("{name} {y}"))
        };
        return Some(match next_year {
            Some(y) => {
                let end = if m == 12 {
                    ymd(y + 1, 1)?
                } else {
                    ymd(y, m + 1)?
                };
                (range(ymd(y, m)?, end, label(Some(y))), 2)
            }
            None => (
                AskWhen::Months {
                    months: vec![m],
                    label: label(None),
                },
                1,
            ),
        });
    }
    let season: Option<(&str, [u32; 3])> = match first {
        "summer" | "sommer" => Some(("Summer", [6, 7, 8])),
        "winter" => Some(("Winter", [12, 1, 2])),
        "spring" | "fruhling" => Some(("Spring", [3, 4, 5])),
        "autumn" | "fall" | "herbst" => Some(("Autumn", [9, 10, 11])),
        _ => None,
    };
    if let Some((name, months)) = season {
        return Some(match next_year {
            Some(y) if months[0] == 12 => {
                (range(ymd(y, 12)?, ymd(y + 1, 3)?, format!("{name} {y}")), 2)
            }
            Some(y) => (
                range(
                    ymd(y, months[0])?,
                    ymd(y, months[2] + 1)?,
                    format!("{name} {y}"),
                ),
                2,
            ),
            None => (
                AskWhen::Months {
                    months: months.to_vec(),
                    label: name.to_string(),
                },
                1,
            ),
        });
    }
    if matches!(first, "christmas" | "weihnachten" | "xmas") {
        return Some(match next_year {
            Some(y) => (
                range(
                    NaiveDate::from_ymd_opt(y, 12, 20)?,
                    NaiveDate::from_ymd_opt(y, 12, 27)?,
                    format!("Christmas {y}"),
                ),
                2,
            ),
            None => (
                AskWhen::Months {
                    months: vec![12],
                    label: "December".into(),
                },
                1,
            ),
        });
    }
    let second = tokens.get(1).map(String::as_str);
    let y = today.year();
    let last = matches!(first, "last" | "letztes" | "letzten" | "letzter");
    let this = matches!(first, "this" | "dieses" | "diesem" | "diesen");
    if (last || this)
        && tokens.len() > 1
        && let Some((AskWhen::Months { months, label }, 1)) = parse_date(&tokens[1..], today)
    {
        let span = |y: i32| -> Option<(NaiveDate, NaiveDate)> {
            let (m0, m1) = (months[0], *months.last()?);
            let from = ymd(y, m0)?;
            let to_year = if m1 < m0 { y + 1 } else { y };
            let to = if m1 == 12 {
                ymd(to_year + 1, 1)?
            } else {
                ymd(to_year, m1 + 1)?
            };
            Some((from, to))
        };
        let mut year = y;
        if last {
            while span(year).is_some_and(|(_, to)| to > today) {
                year -= 1;
            }
        } else if months[0] == 12 && today.month() <= 2 {
            year -= 1;
        }
        let (from, to) = span(year)?;
        return Some((range(from, to, format!("{label} {year}")), 2));
    }
    match (first, second) {
        ("last" | "letztes" | "letzten", Some("year" | "jahr")) => {
            Some((range(ymd(y - 1, 1)?, ymd(y, 1)?, (y - 1).to_string()), 2))
        }
        ("this" | "dieses" | "diesem", Some("year" | "jahr")) => {
            Some((range(ymd(y, 1)?, ymd(y + 1, 1)?, y.to_string()), 2))
        }
        ("today" | "heute", _) => Some((range(today, today.succ_opt()?, "Today".into()), 1)),
        ("yesterday" | "gestern", _) => {
            Some((range(today.pred_opt()?, today, "Yesterday".into()), 1))
        }
        _ => None,
    }
}

fn month_name(m: u32) -> &'static str {
    [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ][(m - 1) as usize]
}

fn is_common_album_span(span: &[String]) -> bool {
    span.len() == 1
        && (JOINERS.contains(&span[0].as_str())
            || QUESTION_STOPWORDS.contains(&span[0].as_str())
            || span[0].len() < 3)
}

fn find_person<'a>(
    span: &[String],
    names: &[(Vec<String>, usize)],
    lexicon: &'a AskLexicon,
) -> Option<&'a LexiconPerson> {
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
    names
        .iter()
        .filter(|(w, _)| w.len() > span.len() && span_eq(&w[..span.len()], span))
        .map(|(_, i)| &lexicon.people[*i])
        .max_by_key(|p| (p.photos, p.me))
}

fn find_person_partial<'a>(
    token: &str,
    names: &[(Vec<String>, usize)],
    lexicon: &'a AskLexicon,
) -> Option<&'a LexiconPerson> {
    let t_chars = token.chars().count();
    if let Some(p) = names
        .iter()
        .filter(|(w, _)| w.len() > 1 && w[1..].iter().any(|part| tok_eq(part, token)))
        .map(|(_, i)| &lexicon.people[*i])
        .max_by_key(|p| (p.photos, p.me))
    {
        return Some(p);
    }
    if t_chars < 4 || PREFIX_STOP.contains(&token) || QUESTION_STOPWORDS.contains(&token) {
        return None;
    }
    if let Some(p) = names
        .iter()
        .filter(|(w, _)| tok_starts_with(&w[0], token) && t_chars * 2 >= w[0].chars().count())
        .map(|(_, i)| &lexicon.people[*i])
        .max_by_key(|p| (p.photos, p.me))
    {
        return Some(p);
    }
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

/// Parses a natural-language question into structured entities (people, places,
/// albums, dates, media type), question intent, and residual free-text terms.
pub(crate) fn parse_question(
    query: &str,
    lexicon: &AskLexicon,
    today: NaiveDate,
) -> ParsedQuestion {
    let raw_tokens = raw_words(query);
    let tokens: Vec<String> = raw_tokens.iter().map(|t| fold(t)).collect();
    let mut parsed = ParsedQuestion {
        intent: detect_intent(&tokens),
        ..Default::default()
    };
    let mut claimed = vec![false; tokens.len()];

    let person_names: Vec<(Vec<String>, usize)> = lexicon
        .people
        .iter()
        .enumerate()
        .map(|(i, p)| (folded_words(&p.name), i))
        .filter(|(w, _)| !w.is_empty())
        .collect();

    // Pass 1: longest-span matches for people, places, and albums.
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
            } else if let Some(place) = lexicon
                .places
                .iter()
                .find(|p| span_eq(&folded_words(&p.name), span))
            {
                if !parsed.places.iter().any(|(name, _)| *name == place.name) {
                    parsed
                        .places
                        .push((place.name.clone(), place.places.clone()));
                }
            } else if let Some(album) = lexicon
                .albums
                .iter()
                .find(|a| span_eq(&folded_words(&a.title), span) && !is_common_album_span(span))
            {
                if !parsed.albums.iter().any(|(id, _)| *id == album.id) {
                    parsed.albums.push((album.id, album.title.clone()));
                }
            } else {
                at += 1;
                continue;
            }
            claimed[at..at + len].iter_mut().for_each(|c| *c = true);
            at += len;
        }
    }

    // Pass 2: owner pronouns, media type, and dates.
    let mut i = 0;
    while i < tokens.len() {
        if claimed[i] {
            i += 1;
            continue;
        }
        let t = tokens[i].as_str();
        if ME_TOKENS.contains(&t) {
            if let Some(me) = lexicon.people.iter().find(|p| p.me)
                && !parsed.people.iter().any(|(id, _, _)| *id == me.id)
            {
                parsed
                    .people
                    .push((me.id, me.name.clone(), me.kind.clone()));
            }
            claimed[i] = true;
        } else if VIDEO_TOKENS.contains(&t) {
            parsed.media_type = Some("video".into());
            claimed[i] = true;
        } else if PHOTO_TOKENS.contains(&t) && parsed.media_type.is_none() {
            parsed.media_type = Some("photo".into());
            claimed[i] = true;
        } else if parsed.when.is_none()
            && let Some((when, used)) = parse_date(&tokens[i..], today)
        {
            parsed.when = Some(when);
            claimed[i..i + used].iter_mut().for_each(|c| *c = true);
            i += used;
            continue;
        }
        i += 1;
    }

    // Pass 3: partial person matching (surnames, middle names, safe prefixes).
    for (idx, token) in tokens.iter().enumerate() {
        if claimed[idx]
            || token.chars().count() < 3
            || JOINERS.contains(&token.as_str())
            || QUESTION_STOPWORDS.contains(&token.as_str())
        {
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

    // Residual free-text terms, stripping joiners and natural-language question boilerplate.
    let remaining: Vec<&str> = raw_tokens
        .iter()
        .zip(&tokens)
        .zip(&claimed)
        .filter(|(_, c)| !**c)
        .filter(|((_, folded), _)| {
            let f = folded.as_str();
            !JOINERS.contains(&f) && !QUESTION_STOPWORDS.contains(&f)
        })
        .map(|((raw, _), _)| raw.as_str())
        .collect();
    if !remaining.is_empty() {
        parsed.text = Some(remaining.join(" "));
    }
    parsed
}

async fn load_lexicon(c: &deadpool_postgres::Object) -> ApiResult<AskLexicon> {
    let (people_rows, place_rows, album_rows) = tokio::try_join!(
        c.query(
            "SELECT p.id, p.display_name, p.kind, p.face_count, coalesce(p.is_me, false)
               FROM persons p
              WHERE p.merged_into IS NULL AND NOT p.hidden AND p.display_name IS NOT NULL",
            &[],
        ),
        c.query("SELECT id, name, admin1, cc FROM places", &[]),
        c.query("SELECT id, title FROM albums", &[]),
    )?;

    let people = people_rows
        .iter()
        .map(|r| LexiconPerson {
            id: r.get(0),
            name: r.get(1),
            kind: r.get(2),
            photos: i64::from(r.get::<_, i32>(3)),
            me: r.get(4),
        })
        .collect();

    let mut by_name: HashMap<String, (String, Vec<i64>)> = HashMap::new();
    let mut add_place = |name: &str, id: i64| {
        let key = fold(name);
        if key.trim().is_empty() {
            return;
        }
        by_name
            .entry(key)
            .or_insert_with(|| (name.to_string(), Vec::new()))
            .1
            .push(id);
    };
    for r in &place_rows {
        let id: i64 = r.get(0);
        if let Some(name) = r.get::<_, Option<String>>(1) {
            add_place(&name, id);
        }
        if let Some(region) = r.get::<_, Option<String>>(2) {
            add_place(&region, id);
        }
        if let Some(cc) = r.get::<_, Option<String>>(3)
            && let Some((_, names)) = COUNTRIES.iter().find(|(code, _)| *code == cc)
        {
            for name in *names {
                add_place(&capitalized(name), id);
            }
        }
    }
    let places = by_name
        .into_values()
        .map(|(name, mut ids)| {
            ids.sort_unstable();
            ids.dedup();
            LexiconPlace { name, places: ids }
        })
        .collect();

    let albums = album_rows
        .iter()
        .map(|r| LexiconAlbum {
            id: r.get(0),
            title: r.get(1),
        })
        .collect();

    Ok(AskLexicon {
        people,
        places,
        albums,
    })
}

fn capitalized(name: &str) -> String {
    name.split(' ')
        .map(|w| {
            let mut c = w.chars();
            c.next()
                .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// Text & Timestamped Transcript Segment Matching
// ---------------------------------------------------------------------------

/// Extracts the best matching spoken snippet and its `start_s` timestamp from
/// `asset_transcripts.segments` JSONB, falling back to `full_text` when no
/// structured segments are available.
pub(crate) fn match_transcript_segment(
    segments_json: &Value,
    full_text: &str,
    query: &str,
) -> (Option<String>, Option<f64>) {
    let segments: Vec<TranscriptSegment> =
        serde_json::from_value(segments_json.clone()).unwrap_or_default();
    let q_folded = fold(query);
    let q_tokens: Vec<String> = q_folded
        .split_whitespace()
        .filter(|t| t.chars().count() >= 2)
        .map(str::to_string)
        .collect();

    if !segments.is_empty() && !q_tokens.is_empty() {
        let mut best: Option<(usize, usize, f64, String)> = None;
        let q_phrase = q_tokens.join(" ");

        for seg in &segments {
            let seg_clean = seg.text.split_whitespace().collect::<Vec<_>>().join(" ");
            if seg_clean.is_empty() {
                continue;
            }
            let seg_folded = fold(&seg_clean);
            let phrase_bonus = usize::from(!q_phrase.is_empty() && seg_folded.contains(&q_phrase));
            let token_hits = q_tokens
                .iter()
                .filter(|tok| seg_folded.contains(tok.as_str()))
                .count();
            if phrase_bonus == 0 && token_hits == 0 {
                continue;
            }
            let replace = match &best {
                None => true,
                Some((best_phrase, best_hits, best_ts, _)) => {
                    (phrase_bonus, token_hits) > (*best_phrase, *best_hits)
                        || ((phrase_bonus, token_hits) == (*best_phrase, *best_hits)
                            && seg.start_s < *best_ts)
                }
            };
            if replace {
                best = Some((
                    phrase_bonus,
                    token_hits,
                    seg.start_s.max(0.0),
                    truncate_snippet(&seg_clean, 160),
                ));
            }
        }

        if let Some((_, _, ts, text)) = best {
            return (Some(text), Some(ts));
        }
    }

    let fallback = extract_snippet(full_text, query);
    let first_ts = segments
        .iter()
        .find(|s| !s.text.trim().is_empty())
        .map(|s| s.start_s.max(0.0));
    (fallback, first_ts)
}

/// Extracts a compact UTF-8 snippet (~60 chars each side) around the best
/// match of `query` in `text`.
pub(crate) fn extract_snippet(text: &str, query: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let capped = if trimmed.len() > 262_144 {
        let mut end = 262_144;
        while !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        &trimmed[..end]
    } else {
        trimmed
    };

    let lower_haystack = capped.to_lowercase();
    let query_trimmed = query.trim();

    let found = if !query_trimmed.is_empty() {
        let lower_query = query_trimmed.to_lowercase();
        if let Some(byte_pos) = lower_haystack.find(&lower_query) {
            Some((byte_pos, lower_query.chars().count()))
        } else {
            let mut tokens: Vec<String> = lower_query
                .split(|c: char| !c.is_alphanumeric())
                .filter(|t| !t.is_empty())
                .map(str::to_string)
                .collect();
            tokens.sort_by_key(|t| std::cmp::Reverse(t.chars().count()));
            tokens.into_iter().find_map(|tok| {
                lower_haystack
                    .find(&tok)
                    .map(|pos| (pos, tok.chars().count()))
            })
        }
    } else {
        None
    };

    let (start_char, take_chars) = match found {
        Some((byte_pos, needle_chars)) => {
            let char_before = lower_haystack[..byte_pos].chars().count();
            let start = char_before.saturating_sub(60);
            let take = (char_before - start) + needle_chars + 60;
            (start, take)
        }
        None => (0, 140),
    };

    let mut iter = capped.chars().skip(start_char);
    let raw_slice: String = iter.by_ref().take(take_chars).collect();
    let has_more = iter.next().is_some() || capped.len() < trimmed.len();
    let normalized = raw_slice.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }
    Some(format!(
        "{}{}{}",
        if start_char > 0 { "…" } else { "" },
        normalized,
        if has_more { "…" } else { "" },
    ))
}

fn truncate_snippet(text: &str, max_chars: usize) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut iter = normalized.chars();
    let head: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn format_timestamp(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

// ---------------------------------------------------------------------------
// Candidate Scoring & Ranking
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
pub(crate) struct CandidateEvidence {
    pub score: f32,
    pub reasons: Vec<String>,
    pub snippet: Option<String>,
    pub snippet_priority: u8,
    pub timestamp_s: Option<f64>,
}

impl CandidateEvidence {
    /// Reinforces a candidate asset with an independent signal.
    pub fn add_signal(
        &mut self,
        weight: f32,
        reason: impl Into<String>,
        snippet: Option<(String, u8, Option<f64>)>,
    ) {
        if weight > 0.0 {
            if self.score == 0.0 {
                self.score = weight;
            } else {
                // Multi-signal reinforcement: strongest signal + diminishing additive boost.
                self.score = self.score.max(weight) + 0.25 * self.score.min(weight);
            }
        }
        let reason = reason.into();
        if !self.reasons.contains(&reason) {
            self.reasons.push(reason);
        }
        if let Some((text, priority, ts)) = snippet
            && priority >= self.snippet_priority
            && !text.is_empty()
        {
            self.snippet = Some(text);
            self.snippet_priority = priority;
            if ts.is_some() {
                self.timestamp_s = ts;
            }
        }
    }
}

/// Ranks candidates by `(score DESC, taken_at DESC, asset_id ASC)` and collapses
/// near-duplicate pairs so the highest-scoring representative is kept.
pub(crate) fn rank_and_dedup_citations(
    mut citations: Vec<AskCitation>,
    near_duplicate_pairs: &[(String, String)],
    limit: usize,
) -> Vec<AskCitation> {
    citations.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.taken_at.cmp(&a.taken_at))
            .then_with(|| a.asset_id.cmp(&b.asset_id))
    });

    let mut dup_adj: HashMap<&str, Vec<&str>> = HashMap::new();
    for (a, b) in near_duplicate_pairs {
        dup_adj.entry(a.as_str()).or_default().push(b.as_str());
        dup_adj.entry(b.as_str()).or_default().push(a.as_str());
    }

    let mut kept: Vec<AskCitation> = Vec::with_capacity(citations.len().min(limit));
    let mut suppressed: HashSet<String> = HashSet::new();

    for c in citations {
        if suppressed.contains(&c.asset_id) {
            continue;
        }
        if let Some(neighbors) = dup_adj.get(c.asset_id.as_str()) {
            for &n in neighbors {
                suppressed.insert(n.to_string());
            }
        }
        kept.push(c);
        if kept.len() >= limit {
            break;
        }
    }
    kept
}

// ---------------------------------------------------------------------------
// Grounded Answer Synthesis (100% Postgres Facts, Zero Hallucination)
// ---------------------------------------------------------------------------

pub(crate) fn synthesize_answer(
    parsed: &ParsedQuestion,
    total_matches: usize,
    citations: &[AskCitation],
    related_people: &[AskRelatedPerson],
    related_events: &[AskRelatedEvent],
) -> String {
    if total_matches == 0 {
        let mut msg = String::from("No matching photos or videos were found");
        let mut criteria = Vec::new();
        if !parsed.people.is_empty() {
            let names: Vec<&str> = parsed.people.iter().map(|(_, n, _)| n.as_str()).collect();
            criteria.push(format!("with {}", names.join(" and ")));
        }
        if !parsed.places.is_empty() {
            let names: Vec<&str> = parsed.places.iter().map(|(n, _)| n.as_str()).collect();
            criteria.push(format!("in {}", names.join(" or ")));
        }
        if let Some(when) = &parsed.when {
            criteria.push(format!("during {}", when.label()));
        }
        if let Some(text) = &parsed.text {
            criteria.push(format!("matching \"{text}\""));
        }
        if !criteria.is_empty() {
            msg.push(' ');
            msg.push_str(&criteria.join(" "));
        }
        msg.push('.');
        if !related_events.is_empty() {
            let titles: Vec<&str> = related_events
                .iter()
                .take(2)
                .map(|e| e.title.as_str())
                .collect();
            msg.push_str(&format!(" Related life events: {}.", titles.join(", ")));
        }
        return msg;
    }

    let video_count = citations.iter().filter(|c| c.media_type == "video").count();
    let photo_count = citations.len().saturating_sub(video_count);
    let media_noun = match (parsed.media_type.as_deref(), total_matches) {
        (Some("video"), 1) => "video",
        (Some("video"), _) => "videos",
        (Some("photo"), 1) => "photo",
        (Some("photo"), _) => "photos",
        (_, 1) => {
            if video_count == 1 {
                "video"
            } else {
                "photo"
            }
        }
        _ => "items",
    };

    let mut parts: Vec<String> = Vec::new();

    // 1. Grounded count + date span
    let mut dates: Vec<DateTime<Utc>> = citations.iter().filter_map(|c| c.taken_at).collect();
    dates.sort();
    let date_clause = match (dates.first(), dates.last()) {
        (Some(first), Some(last)) => {
            let f = first.format("%Y-%m-%d").to_string();
            let l = last.format("%Y-%m-%d").to_string();
            if f == l {
                format!(" on {f}")
            } else {
                format!(" spanning {f} to {l}")
            }
        }
        _ => String::new(),
    };

    let breakdown = if total_matches > 1
        && photo_count > 0
        && video_count > 0
        && total_matches == citations.len()
    {
        let p_word = if photo_count == 1 { "photo" } else { "photos" };
        let v_word = if video_count == 1 { "video" } else { "videos" };
        format!(" ({photo_count} {p_word}, {video_count} {v_word})")
    } else {
        String::new()
    };

    let intro = match parsed.intent {
        QuestionIntent::Count => {
            format!("Found {total_matches} matching {media_noun}{breakdown}{date_clause}.")
        }
        _ => format!("Found {total_matches} matching {media_noun}{breakdown}{date_clause}."),
    };
    parts.push(intro);

    // 2. Top places (ordered by frequency across hydrated citations)
    let mut place_counts: HashMap<&str, usize> = HashMap::new();
    for c in citations {
        if let Some(place) = c.place.as_deref()
            && !place.is_empty()
        {
            *place_counts.entry(place).or_default() += 1;
        }
    }
    if !place_counts.is_empty() {
        let mut ranked_places: Vec<(&str, usize)> = place_counts.into_iter().collect();
        ranked_places.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        let top: Vec<String> = ranked_places
            .into_iter()
            .take(3)
            .map(|(name, n)| format!("{name} ({n})"))
            .collect();
        parts.push(format!("Top places: {}.", top.join(", ")));
    }

    // 3. Co-appearing people from person_connections
    if !related_people.is_empty() {
        let top_people: Vec<String> = related_people
            .iter()
            .take(4)
            .map(|p| {
                if p.shared_assets > 0 {
                    format!("{} ({} shared)", p.name, p.shared_assets)
                } else {
                    p.name.clone()
                }
            })
            .collect();
        parts.push(format!("Co-appearing people: {}.", top_people.join(", ")));
    }

    // 4. Related life events
    if !related_events.is_empty() {
        let top_events: Vec<String> = related_events
            .iter()
            .take(3)
            .map(|e| format!("{} ({})", e.title, e.start_at.format("%Y-%m-%d")))
            .collect();
        parts.push(format!("Life events: {}.", top_events.join(", ")));
    }

    // 5. Matched quotes/snippets (preferring timestamped video speech quotes)
    if let Some(hit) = citations
        .iter()
        .find(|c| c.snippet.is_some() && c.timestamp_s.is_some())
        .or_else(|| citations.iter().find(|c| c.snippet.is_some()))
        && let Some(snippet) = hit.snippet.as_deref()
    {
        if let Some(ts) = hit.timestamp_s {
            parts.push(format!(
                "Matched speech at {}: \"{}\".",
                format_timestamp(ts),
                snippet
            ));
        } else {
            parts.push(format!("Matched text: \"{}\".", snippet));
        }
    }

    parts.join(" ")
}

// ---------------------------------------------------------------------------
// Parallel Postgres Multi-Hop Query Execution
// ---------------------------------------------------------------------------

async fn detect_captions_column(c: &deadpool_postgres::Object) -> ApiResult<Option<&'static str>> {
    let exists: bool = c
        .query_one(
            "SELECT to_regclass('public.asset_captions') IS NOT NULL",
            &[],
        )
        .await?
        .get(0);
    if !exists {
        return Ok(None);
    }
    let rows = c
        .query(
            "SELECT column_name
               FROM information_schema.columns
              WHERE table_schema = 'public' AND table_name = 'asset_captions'",
            &[],
        )
        .await?;
    let cols: HashSet<String> = rows.into_iter().map(|r| r.get(0)).collect();
    for candidate in ["caption", "text", "summary", "description"] {
        if cols.contains(candidate) {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

pub async fn run_ask(app: &App, raw_query: &str, limit: Option<usize>) -> ApiResult<AskResponse> {
    let query = raw_query.trim().to_string();
    let limit = limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);

    if query.is_empty() {
        return Ok(AskResponse {
            query,
            answer: "Please provide a question to search your photo library.".into(),
            total_matches: 0,
            citations: vec![],
            related_people: vec![],
            related_events: vec![],
        });
    }

    let c = app.pool.get().await?;
    let (lexicon, captions_col) = tokio::try_join!(load_lexicon(&c), detect_captions_column(&c))?;

    let today = Utc::now().with_timezone(&app.cfg.tz).date_naive();
    let parsed = parse_question(&query, &lexicon, today);

    let person_ids: Vec<i64> = parsed.people.iter().map(|(id, _, _)| *id).collect();
    let person_id_strs: Vec<String> = person_ids.iter().map(i64::to_string).collect();
    let person_name_by_id: HashMap<i64, String> = parsed
        .people
        .iter()
        .map(|(id, name, _)| (*id, name.clone()))
        .collect();

    let place_ids: Vec<i64> = parsed
        .places
        .iter()
        .flat_map(|(_, ids)| ids.iter().copied())
        .collect();
    let place_id_strs: Vec<String> = place_ids.iter().map(i64::to_string).collect();
    let place_label_by_id: HashMap<String, String> = parsed
        .places
        .iter()
        .flat_map(|(label, ids)| ids.iter().map(move |id| (id.to_string(), label.clone())))
        .collect();

    let album_ids: Vec<i64> = parsed.albums.iter().map(|(id, _)| *id).collect();
    let album_name_by_id: HashMap<i64, String> = parsed.albums.iter().cloned().collect();

    let text_query = parsed.text.clone().unwrap_or_default();
    let has_text = text_query.chars().count() >= 2;
    let text_like = format!("%{}%", util::like_escape(&text_query));

    let (range_from, range_to, months_filter): (
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
        Vec<i32>,
    ) = match &parsed.when {
        Some(AskWhen::Range { from, to, .. }) => (
            from.and_hms_opt(0, 0, 0).map(|dt| dt.and_utc()),
            to.and_hms_opt(0, 0, 0).map(|dt| dt.and_utc()),
            vec![],
        ),
        Some(AskWhen::Months { months, .. }) => {
            (None, None, months.iter().map(|&m| m as i32).collect())
        }
        None => (None, None, vec![]),
    };

    // Signal 1: faces + persons
    let faces_fut = async {
        if person_ids.is_empty() {
            return Ok::<Vec<tokio_postgres::Row>, tokio_postgres::Error>(vec![]);
        }
        let sql = format!(
            "SELECT f.asset_id, array_agg(DISTINCT f.person_id)
               FROM faces f
               JOIN assets ON assets.id = f.asset_id
              WHERE f.person_id = ANY($1)
                AND {VISIBLE}
                AND ($2::text IS NULL OR assets.type = $2)
              GROUP BY f.asset_id, assets.taken_at
              ORDER BY cardinality(array_agg(DISTINCT f.person_id)) DESC,
                       assets.taken_at DESC NULLS LAST
              LIMIT $3"
        );
        c.query(&sql, &[&person_ids, &parsed.media_type, &MAX_SIGNAL_ROWS])
            .await
    };

    // Signal 2: places (taken_at edges)
    let places_fut = async {
        if place_id_strs.is_empty() {
            return Ok::<Vec<tokio_postgres::Row>, tokio_postgres::Error>(vec![]);
        }
        let sql = format!(
            "SELECT e.src_id, e.dst_id
               FROM edges e
               JOIN assets ON assets.id = e.src_id
              WHERE e.rel = 'taken_at'
                AND e.src_type = 'asset'
                AND e.dst_type = 'place'
                AND e.dst_id = ANY($1)
                AND {VISIBLE}
                AND ($2::text IS NULL OR assets.type = $2)
              ORDER BY assets.taken_at DESC NULLS LAST
              LIMIT $3"
        );
        c.query(
            &sql,
            &[&place_id_strs, &parsed.media_type, &MAX_SIGNAL_ROWS],
        )
        .await
    };

    // Signal 3: albums
    let albums_fut = async {
        if album_ids.is_empty() {
            return Ok::<Vec<tokio_postgres::Row>, tokio_postgres::Error>(vec![]);
        }
        let sql = format!(
            "SELECT aa.asset_id, aa.album_id
               FROM album_assets aa
               JOIN assets ON assets.id = aa.asset_id
              WHERE aa.album_id = ANY($1)
                AND {VISIBLE}
                AND ($2::text IS NULL OR assets.type = $2)
              ORDER BY assets.taken_at DESC NULLS LAST
              LIMIT $3"
        );
        c.query(&sql, &[&album_ids, &parsed.media_type, &MAX_SIGNAL_ROWS])
            .await
    };

    // Signal 4: date / media-type direct assets (when date or media_type is specified)
    let date_fut = async {
        if parsed.when.is_none() && parsed.media_type.is_none() {
            return Ok::<Vec<tokio_postgres::Row>, tokio_postgres::Error>(vec![]);
        }
        let sql = format!(
            "SELECT assets.id
               FROM assets
              WHERE {VISIBLE}
                AND ($1::text IS NULL OR assets.type = $1)
                AND ($2::timestamptz IS NULL OR assets.taken_at >= $2)
                AND ($3::timestamptz IS NULL OR assets.taken_at < $3)
                AND (cardinality($4::int4[]) = 0
                     OR EXTRACT(MONTH FROM assets.taken_at)::int4 = ANY($4))
              ORDER BY assets.taken_at DESC NULLS LAST
              LIMIT $5"
        );
        c.query(
            &sql,
            &[
                &parsed.media_type,
                &range_from,
                &range_to,
                &months_filter,
                &MAX_SIGNAL_ROWS,
            ],
        )
        .await
    };

    // Signal 5: life_events matching people, places, dates, or free text
    let events_fut = async {
        if person_ids.is_empty() && place_id_strs.is_empty() && parsed.when.is_none() && !has_text {
            return Ok::<Vec<tokio_postgres::Row>, tokio_postgres::Error>(vec![]);
        }
        let sql = "SELECT le.id,
                          le.title,
                          le.start_at,
                          le.end_at,
                          p.name AS place_name,
                          le.asset_count,
                          le.people_ids,
                          le.summary,
                          le.cover_asset_id
                     FROM life_events le
                     LEFT JOIN places p ON p.id::text = le.place_id
                    WHERE (cardinality($1::bigint[]) > 0 AND le.people_ids && $1)
                       OR (cardinality($2::text[]) > 0 AND le.place_id = ANY($2))
                       OR ($3::timestamptz IS NOT NULL AND $4::timestamptz IS NOT NULL
                           AND le.end_at >= $3 AND le.start_at < $4)
                       OR (cardinality($5::int4[]) > 0
                           AND EXTRACT(MONTH FROM le.start_at)::int4 = ANY($5))
                       OR ($6::bool AND (le.title ILIKE $7 ESCAPE '\\' OR le.summary ILIKE $7 ESCAPE '\\'))
                    ORDER BY le.start_at DESC, le.asset_count DESC
                    LIMIT $8";
        c.query(
            sql,
            &[
                &person_ids,
                &place_id_strs,
                &range_from,
                &range_to,
                &months_filter,
                &has_text,
                &text_like,
                &MAX_RELATED_EVENTS,
            ],
        )
        .await
    };

    // Signal 6: edges `mentions` (OCR/transcript person mentions)
    let mentions_fut = async {
        if person_id_strs.is_empty() {
            return Ok::<Vec<tokio_postgres::Row>, tokio_postgres::Error>(vec![]);
        }
        let sql = format!(
            "SELECT e.src_id, e.dst_id, COALESCE(e.confidence, 1.0)::real
               FROM edges e
               JOIN assets ON assets.id = e.src_id
              WHERE e.rel = $1
                AND e.src_type = 'asset'
                AND e.dst_type = 'person'
                AND e.dst_id = ANY($2)
                AND {VISIBLE}
                AND ($3::text IS NULL OR assets.type = $3)
              ORDER BY COALESCE(e.confidence, 1.0) DESC, assets.taken_at DESC NULLS LAST
              LIMIT $4"
        );
        c.query(
            &sql,
            &[
                &REL_MENTIONS,
                &person_id_strs,
                &parsed.media_type,
                &MAX_SIGNAL_ROWS,
            ],
        )
        .await
    };

    // Signal 7: asset_text (OCR)
    let ocr_fut = async {
        if !has_text {
            return Ok::<Vec<tokio_postgres::Row>, tokio_postgres::Error>(vec![]);
        }
        let sql = format!(
            "SELECT at.asset_id, at.text
               FROM asset_text at
               JOIN assets ON assets.id = at.asset_id
              WHERE at.text ILIKE $1 ESCAPE '\\'
                AND {VISIBLE}
                AND ($2::text IS NULL OR assets.type = $2)
              ORDER BY assets.taken_at DESC NULLS LAST
              LIMIT $3"
        );
        c.query(&sql, &[&text_like, &parsed.media_type, &MAX_SIGNAL_ROWS])
            .await
    };

    // Signal 8: asset_transcripts (video speech + segments JSONB)
    let transcripts_fut = async {
        if !has_text {
            return Ok::<Vec<tokio_postgres::Row>, tokio_postgres::Error>(vec![]);
        }
        let sql = format!(
            "SELECT t.asset_id,
                    t.text,
                    t.segments,
                    ts_rank_cd(to_tsvector('simple', t.text), plainto_tsquery('simple', $1))::real AS rank
               FROM asset_transcripts t
               JOIN assets ON assets.id = t.asset_id
              WHERE (to_tsvector('simple', t.text) @@ plainto_tsquery('simple', $1)
                     OR t.text ILIKE $2 ESCAPE '\\'
                     OR t.text % $1)
                AND {VISIBLE}
                AND ($3::text IS NULL OR assets.type = $3)
              ORDER BY rank DESC, assets.taken_at DESC NULLS LAST
              LIMIT $4"
        );
        c.query(
            &sql,
            &[
                &text_query,
                &text_like,
                &parsed.media_type,
                &MAX_SIGNAL_ROWS,
            ],
        )
        .await
    };

    // Signal 9: optional asset_captions (only when table exists)
    let captions_fut = async {
        let Some(col) = captions_col else {
            return Ok::<Vec<tokio_postgres::Row>, tokio_postgres::Error>(vec![]);
        };
        if !has_text {
            return Ok::<Vec<tokio_postgres::Row>, tokio_postgres::Error>(vec![]);
        }
        let sql = format!(
            "SELECT ac.asset_id, ac.{col}
               FROM asset_captions ac
               JOIN assets ON assets.id = ac.asset_id
              WHERE (to_tsvector('simple', ac.{col}) @@ plainto_tsquery('simple', $1)
                     OR ac.{col} ILIKE $2 ESCAPE '\\')
                AND {VISIBLE}
                AND ($3::text IS NULL OR assets.type = $3)
              ORDER BY assets.taken_at DESC NULLS LAST
              LIMIT $4"
        );
        c.query(
            &sql,
            &[
                &text_query,
                &text_like,
                &parsed.media_type,
                &MAX_SIGNAL_ROWS,
            ],
        )
        .await
    };

    let (
        face_rows,
        place_rows,
        album_rows,
        date_rows,
        event_rows,
        mention_rows,
        ocr_rows,
        transcript_rows,
        caption_rows,
    ) = tokio::try_join!(
        faces_fut,
        places_fut,
        albums_fut,
        date_fut,
        events_fut,
        mentions_fut,
        ocr_fut,
        transcripts_fut,
        captions_fut,
    )?;

    let mut evidence: HashMap<String, CandidateEvidence> = HashMap::new();

    // 1. Apply face hits
    for row in &face_rows {
        let asset_id: String = row.get(0);
        let matched_pids: Vec<i64> = row.get(1);
        let entry = evidence.entry(asset_id).or_default();
        let all_present = !person_ids.is_empty() && matched_pids.len() >= person_ids.len();
        let base = if all_present { 1.0 } else { 0.6 };
        for pid in matched_pids {
            let label = person_name_by_id
                .get(&pid)
                .map(|n| format!("person:{n}"))
                .unwrap_or_else(|| format!("person:{pid}"));
            entry.add_signal(base, label, None);
        }
    }

    // 2. Apply place hits
    for row in &place_rows {
        let asset_id: String = row.get(0);
        let dst_id: String = row.get(1);
        let label = place_label_by_id
            .get(&dst_id)
            .map(|n| format!("place:{n}"))
            .unwrap_or_else(|| format!("place:{dst_id}"));
        evidence
            .entry(asset_id)
            .or_default()
            .add_signal(0.85, label, None);
    }

    // 3. Apply album hits
    for row in &album_rows {
        let asset_id: String = row.get(0);
        let aid: i64 = row.get(1);
        let label = album_name_by_id
            .get(&aid)
            .map(|n| format!("album:{n}"))
            .unwrap_or_else(|| format!("album:{aid}"));
        evidence
            .entry(asset_id)
            .or_default()
            .add_signal(0.80, label, None);
    }

    // 4. Apply date/media direct hits
    let date_reason = parsed
        .when
        .as_ref()
        .map(|w| format!("date:{}", w.label()))
        .or_else(|| parsed.media_type.as_ref().map(|m| format!("media:{m}")));
    let date_id_set: HashSet<String> = date_rows.iter().map(|r| r.get::<_, String>(0)).collect();
    if let Some(reason) = &date_reason {
        for id in &date_id_set {
            // If other stronger filters exist, date reinforces existing candidates;
            // if date/media is the primary filter, it seeds candidates directly.
            let seed = person_ids.is_empty()
                && place_id_strs.is_empty()
                && album_ids.is_empty()
                && !has_text;
            if seed || evidence.contains_key(id) {
                evidence
                    .entry(id.clone())
                    .or_default()
                    .add_signal(0.65, reason.clone(), None);
            }
        }
    }

    // 5. Apply life_events + traverse `in_event` edges
    let matched_event_ids: Vec<String> = event_rows.iter().map(|r| r.get(0)).collect();
    let event_title_by_id: HashMap<String, String> = event_rows
        .iter()
        .map(|r| (r.get::<_, String>(0), r.get::<_, String>(1)))
        .collect();

    if !matched_event_ids.is_empty() {
        let in_event_sql = format!(
            "SELECT e.src_id, e.dst_id
               FROM edges e
               JOIN assets ON assets.id = e.src_id
              WHERE e.rel = $1
                AND e.src_type = 'asset'
                AND e.dst_type = 'event'
                AND e.dst_id = ANY($2)
                AND {VISIBLE}
                AND ($3::text IS NULL OR assets.type = $3)
              ORDER BY assets.taken_at DESC NULLS LAST
              LIMIT $4"
        );
        let in_event_rows = c
            .query(
                &in_event_sql,
                &[
                    &REL_IN_EVENT,
                    &matched_event_ids,
                    &parsed.media_type,
                    &MAX_SIGNAL_ROWS,
                ],
            )
            .await?;
        for row in in_event_rows {
            let asset_id: String = row.get(0);
            let event_id: String = row.get(1);
            let label = event_title_by_id
                .get(&event_id)
                .map(|t| format!("event:{t}"))
                .unwrap_or_else(|| format!("event:{event_id}"));
            evidence
                .entry(asset_id)
                .or_default()
                .add_signal(0.75, label, None);
        }
    }

    // 6. Apply `mentions` edges
    for row in &mention_rows {
        let asset_id: String = row.get(0);
        let dst_id: String = row.get(1);
        let conf: f32 = row.get(2);
        let label = dst_id
            .parse::<i64>()
            .ok()
            .and_then(|pid| person_name_by_id.get(&pid))
            .map(|n| format!("mention:{n}"))
            .unwrap_or_else(|| "mention".into());
        evidence
            .entry(asset_id)
            .or_default()
            .add_signal(0.90 * conf.clamp(0.5, 1.0), label, None);
    }

    // 7. Apply OCR hits
    for row in &ocr_rows {
        let asset_id: String = row.get(0);
        let ocr_text: String = row.get(1);
        let snippet = extract_snippet(&ocr_text, &text_query).map(|s| (s, 2, None));
        evidence
            .entry(asset_id)
            .or_default()
            .add_signal(0.88, "ocr", snippet);
    }

    // 8. Apply video transcript hits with timestamped segments
    for row in &transcript_rows {
        let asset_id: String = row.get(0);
        let full_text: String = row.get(1);
        let segments_json: Value = row.get(2);
        let rank: f32 = row.get(3);
        let (snippet_text, ts) = match_transcript_segment(&segments_json, &full_text, &text_query);
        let snippet = snippet_text.map(|s| (s, 3, ts));
        let weight = (0.92 + (rank.clamp(0.0, 1.0) * 0.08)).min(1.0);
        evidence
            .entry(asset_id)
            .or_default()
            .add_signal(weight, "transcript", snippet);
    }

    // 9. Apply optional VLM caption hits
    for row in &caption_rows {
        let asset_id: String = row.get(0);
        let caption_text: String = row.get(1);
        let snippet = extract_snippet(&caption_text, &text_query).map(|s| (s, 1, None));
        evidence
            .entry(asset_id)
            .or_default()
            .add_signal(0.82, "caption", snippet);
    }

    // Enforce date filter strictly when a date was explicitly requested
    if parsed.when.is_some() {
        evidence.retain(|id, _| date_id_set.contains(id));
    }

    let total_matches = evidence.len();

    // Pre-sort candidate IDs so we only hydrate the top window (plus headroom for near_duplicate collapse)
    let mut ranked_ids: Vec<(String, f32)> = evidence
        .iter()
        .map(|(id, ev)| (id.clone(), ev.score))
        .collect();
    ranked_ids.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let hydrate_cap = (limit * 2).min(200);
    let candidate_ids: Vec<String> = ranked_ids
        .into_iter()
        .take(hydrate_cap)
        .map(|(id, _)| id)
        .collect();

    // Hydrate citations, near_duplicate edges, related_people, and related_events in parallel
    let (asset_rows, asset_people_rows, dup_rows) = if candidate_ids.is_empty() {
        (vec![], vec![], vec![])
    } else {
        let cand_params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&candidate_ids];
        let dup_params: &[&(dyn tokio_postgres::types::ToSql + Sync)] =
            &[&REL_NEAR_DUPLICATE, &candidate_ids];
        tokio::try_join!(
            c.query(
                "SELECT a.id,
                        a.type,
                        a.taken_at,
                        pl.name AS place_name
                   FROM assets a
                   LEFT JOIN LATERAL (
                       SELECT p.name
                         FROM edges e
                         JOIN places p ON p.id::text = e.dst_id
                        WHERE e.src_type = 'asset'
                          AND e.src_id = a.id
                          AND e.rel = 'taken_at'
                          AND e.dst_type = 'place'
                        LIMIT 1
                   ) pl ON TRUE
                  WHERE a.id = ANY($1)",
                cand_params,
            ),
            c.query(
                "SELECT DISTINCT f.asset_id, p.id, p.display_name
                   FROM faces f
                   JOIN persons p ON p.id = f.person_id
                  WHERE f.asset_id = ANY($1)
                    AND NOT p.hidden
                    AND p.merged_into IS NULL
                    AND p.display_name IS NOT NULL
                  ORDER BY f.asset_id, p.display_name",
                cand_params,
            ),
            c.query(
                "SELECT src_id, dst_id
                   FROM edges
                  WHERE rel = $1
                    AND src_type = 'asset'
                    AND dst_type = 'asset'
                    AND (src_id = ANY($2) OR dst_id = ANY($2))",
                dup_params,
            ),
        )?
    };

    let mut people_by_asset: HashMap<String, Vec<String>> = HashMap::new();
    let mut observed_person_ids: Vec<i64> = Vec::new();
    for r in asset_people_rows {
        let aid: String = r.get(0);
        let pid: i64 = r.get(1);
        let name: String = r.get(2);
        people_by_asset.entry(aid).or_default().push(name);
        if !observed_person_ids.contains(&pid) {
            observed_person_ids.push(pid);
        }
    }

    let raw_citations: Vec<AskCitation> = asset_rows
        .into_iter()
        .filter_map(|r| {
            let asset_id: String = r.get(0);
            let ev = evidence.get(&asset_id)?;
            Some(AskCitation {
                media_type: r.get(1),
                taken_at: r.get(2),
                place: r.get(3),
                people: people_by_asset.remove(&asset_id).unwrap_or_default(),
                reasons: ev.reasons.clone(),
                snippet: ev.snippet.clone(),
                timestamp_s: ev.timestamp_s,
                score: (ev.score * 1000.0).round() / 1000.0,
                asset_id,
            })
        })
        .collect();

    let near_dup_pairs: Vec<(String, String)> =
        dup_rows.into_iter().map(|r| (r.get(0), r.get(1))).collect();

    let citations = rank_and_dedup_citations(raw_citations, &near_dup_pairs, limit);

    // Seed people for `person_connections`: queried people, or top people observed in citations
    let connection_seed_ids: Vec<i64> = if !person_ids.is_empty() {
        person_ids.clone()
    } else {
        observed_person_ids.into_iter().take(5).collect()
    };

    let mut event_people_ids: Vec<i64> = Vec::new();
    for row in &event_rows {
        let pids: Vec<i64> = row.get(6);
        for pid in pids {
            if !event_people_ids.contains(&pid) {
                event_people_ids.push(pid);
            }
        }
    }

    let (conn_rows, event_person_rows) = tokio::try_join!(
        async {
            if connection_seed_ids.is_empty() {
                return Ok::<Vec<tokio_postgres::Row>, tokio_postgres::Error>(vec![]);
            }
            c.query(
                "SELECT other.id,
                        other.display_name,
                        other.kind,
                        MAX(pc.shared_assets)::int4 AS shared_assets,
                        MAX(pc.shared_events)::int4 AS shared_events,
                        MIN(pc.first_seen) AS first_seen,
                        MAX(pc.last_seen) AS last_seen,
                        (array_agg(pc.top_places ORDER BY pc.score DESC))[1] AS top_places,
                        MAX(pc.score)::real AS score
                   FROM (
                       SELECT person_b AS other_id,
                              shared_assets, shared_events, first_seen, last_seen, top_places, score
                         FROM person_connections
                        WHERE person_a = ANY($1)
                       UNION ALL
                       SELECT person_a AS other_id,
                              shared_assets, shared_events, first_seen, last_seen, top_places, score
                         FROM person_connections
                        WHERE person_b = ANY($1)
                   ) pc
                   JOIN persons other
                     ON other.id = pc.other_id
                    AND other.merged_into IS NULL
                    AND NOT other.hidden
                    AND other.display_name IS NOT NULL
                  WHERE NOT (other.id = ANY($1))
                  GROUP BY other.id, other.display_name, other.kind
                  ORDER BY score DESC, shared_assets DESC, other.id ASC
                  LIMIT $2",
                &[&connection_seed_ids, &MAX_RELATED_PEOPLE],
            )
            .await
        },
        async {
            if event_people_ids.is_empty() {
                return Ok::<Vec<tokio_postgres::Row>, tokio_postgres::Error>(vec![]);
            }
            c.query(
                "SELECT id, display_name
                   FROM persons
                  WHERE id = ANY($1)
                    AND merged_into IS NULL
                    AND NOT hidden
                    AND display_name IS NOT NULL",
                &[&event_people_ids],
            )
            .await
        }
    )?;

    let related_people: Vec<AskRelatedPerson> = conn_rows
        .into_iter()
        .map(|r| AskRelatedPerson {
            id: r.get(0),
            name: r.get(1),
            kind: r.get(2),
            shared_assets: r.get(3),
            shared_events: r.get(4),
            first_seen: r.get(5),
            last_seen: r.get(6),
            top_places: r.get::<_, Option<Vec<String>>>(7).unwrap_or_default(),
            score: r.get(8),
        })
        .collect();

    let event_person_map: HashMap<i64, String> = event_person_rows
        .into_iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();

    let related_events: Vec<AskRelatedEvent> = event_rows
        .into_iter()
        .map(|r| {
            let pids: Vec<i64> = r.get(6);
            let people: Vec<String> = pids
                .iter()
                .filter_map(|id| event_person_map.get(id).cloned())
                .collect();
            AskRelatedEvent {
                id: r.get(0),
                title: r.get(1),
                start_at: r.get(2),
                end_at: r.get(3),
                place: r.get(4),
                asset_count: r.get(5),
                people,
                summary: r.get(7),
                cover_asset_id: r.get(8),
            }
        })
        .collect();

    let answer = synthesize_answer(
        &parsed,
        total_matches,
        &citations,
        &related_people,
        &related_events,
    );

    Ok(AskResponse {
        query,
        answer,
        total_matches,
        citations,
        related_people,
        related_events,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    fn sample_lexicon() -> AskLexicon {
        let p = |id, name: &str, kind: &str, photos, me| LexiconPerson {
            id,
            name: name.into(),
            kind: kind.into(),
            photos,
            me,
        };
        AskLexicon {
            people: vec![
                p(1, "Alex Weber", "person", 3000, true),
                p(2, "Sam Klein", "person", 450, false),
                p(3, "Maya Kraft", "person", 220, false),
                p(4, "Rex", "dog", 180, false),
            ],
            places: vec![
                LexiconPlace {
                    name: "Spain".into(),
                    places: vec![10, 11],
                },
                LexiconPlace {
                    name: "Spanien".into(),
                    places: vec![10, 11],
                },
                LexiconPlace {
                    name: "Port Vela".into(),
                    places: vec![11],
                },
                LexiconPlace {
                    name: "Lyon".into(),
                    places: vec![20],
                },
            ],
            albums: vec![LexiconAlbum {
                id: 7,
                title: "Canyon Rafting".into(),
            }],
        }
    }

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, 7).unwrap()
    }

    #[test]
    fn parse_natural_language_questions_with_entities_and_intent() {
        let lex = sample_lexicon();

        let q1 = parse_question(
            "When did I visit Spain with Sam in summer 2024?",
            &lex,
            today(),
        );
        assert_eq!(q1.intent, QuestionIntent::When);
        let pids: Vec<i64> = q1.people.iter().map(|(id, _, _)| *id).collect();
        assert_eq!(pids, vec![2]);
        assert_eq!(q1.places, vec![("Spain".into(), vec![10, 11])]);
        assert_eq!(
            q1.when,
            Some(AskWhen::Range {
                from: NaiveDate::from_ymd_opt(2024, 6, 1).unwrap(),
                to: NaiveDate::from_ymd_opt(2024, 9, 1).unwrap(),
                label: "Summer 2024".into(),
            })
        );
        assert_eq!(q1.text, None);

        let q2 = parse_question(
            "What did Alex say about harbor tickets in videos?",
            &lex,
            today(),
        );
        assert_eq!(q2.intent, QuestionIntent::Spoken);
        assert_eq!(q2.media_type.as_deref(), Some("video"));
        assert_eq!(q2.people[0].0, 1);
        assert_eq!(q2.text.as_deref(), Some("harbor tickets"));

        let q3 = parse_question("Wer war mit mir in Port Vela?", &lex, today());
        assert_eq!(q3.intent, QuestionIntent::Who);
        assert_eq!(q3.people[0].0, 1);
        assert_eq!(q3.places, vec![("Port Vela".into(), vec![11])]);
        assert_eq!(q3.text, None);

        let q4 = parse_question("How many videos of Rex in Canyon Rafting?", &lex, today());
        assert_eq!(q4.intent, QuestionIntent::Count);
        assert_eq!(q4.media_type.as_deref(), Some("video"));
        assert_eq!(q4.people[0].0, 4);
        assert_eq!(q4.albums, vec![(7, "Canyon Rafting".into())]);
        assert_eq!(q4.text, None);
    }

    #[test]
    fn match_transcript_segment_extracts_exact_timestamp_and_snippet() {
        let segments = json!([
            { "start_s": 0.0, "end_s": 4.2, "text": "Welcome to the harbor walk." },
            { "start_s": 18.5, "end_s": 24.0, "text": "We booked the ferry tickets for tomorrow morning." },
            { "start_s": 42.0, "end_s": 47.5, "text": "The lighthouse looks amazing at sunset." }
        ]);
        let full = "Welcome to the harbor walk. We booked the ferry tickets for tomorrow morning. The lighthouse looks amazing at sunset.";

        let (snippet, ts) = match_transcript_segment(&segments, full, "ferry tickets");
        assert_eq!(ts, Some(18.5));
        assert_eq!(
            snippet.as_deref(),
            Some("We booked the ferry tickets for tomorrow morning.")
        );

        // Falls back gracefully when segments JSONB is empty
        let (fallback, ts_none) = match_transcript_segment(&json!([]), full, "lighthouse");
        assert!(fallback.unwrap().contains("lighthouse"));
        assert_eq!(ts_none, None);
    }

    #[test]
    fn citation_ranking_reinforces_signals_and_collapses_near_duplicates() {
        let mut ev1 = CandidateEvidence::default();
        ev1.add_signal(0.85, "place:Spain", None);
        ev1.add_signal(
            0.95,
            "transcript",
            Some(("ferry tickets".into(), 3, Some(18.5))),
        );
        assert!(ev1.score > 0.95);
        assert_eq!(ev1.reasons, vec!["place:Spain", "transcript"]);
        assert_eq!(ev1.timestamp_s, Some(18.5));

        let t1 = Utc.with_ymd_and_hms(2024, 7, 15, 14, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2024, 7, 15, 14, 0, 5).unwrap();
        let t3 = Utc.with_ymd_and_hms(2024, 7, 16, 10, 0, 0).unwrap();

        let citations = vec![
            AskCitation {
                asset_id: "a_dup_low".into(),
                media_type: "photo".into(),
                taken_at: Some(t2),
                place: Some("Port Vela".into()),
                people: vec!["Alex Weber".into()],
                reasons: vec!["place:Spain".into()],
                snippet: None,
                timestamp_s: None,
                score: 0.85,
            },
            AskCitation {
                asset_id: "a_best".into(),
                media_type: "video".into(),
                taken_at: Some(t1),
                place: Some("Port Vela".into()),
                people: vec!["Alex Weber".into(), "Sam Klein".into()],
                reasons: vec!["place:Spain".into(), "transcript".into()],
                snippet: Some("We booked the ferry tickets.".into()),
                timestamp_s: Some(18.5),
                score: 1.16,
            },
            AskCitation {
                asset_id: "a_other".into(),
                media_type: "photo".into(),
                taken_at: Some(t3),
                place: Some("Lyon".into()),
                people: vec!["Alex Weber".into()],
                reasons: vec!["person:Alex Weber".into()],
                snippet: None,
                timestamp_s: None,
                score: 0.90,
            },
        ];

        let ranked =
            rank_and_dedup_citations(citations, &[("a_best".into(), "a_dup_low".into())], 10);
        let ids: Vec<&str> = ranked.iter().map(|c| c.asset_id.as_str()).collect();
        assert_eq!(ids, vec!["a_best", "a_other"]);
    }

    #[test]
    fn synthesize_answer_is_grounded_in_real_facts_and_timestamps() {
        let parsed = ParsedQuestion {
            intent: QuestionIntent::General,
            people: vec![(1, "Alex Weber".into(), "person".into())],
            places: vec![("Spain".into(), vec![10, 11])],
            ..Default::default()
        };

        let empty = synthesize_answer(&parsed, 0, &[], &[], &[]);
        assert!(empty.contains("No matching photos or videos were found"));
        assert!(empty.contains("Alex Weber"));
        assert!(empty.contains("Spain"));

        let t1 = Utc.with_ymd_and_hms(2024, 7, 10, 12, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2024, 7, 18, 18, 30, 0).unwrap();
        let citations = vec![
            AskCitation {
                asset_id: "vid1".into(),
                media_type: "video".into(),
                taken_at: Some(t1),
                place: Some("Port Vela".into()),
                people: vec!["Alex Weber".into(), "Sam Klein".into()],
                reasons: vec!["person:Alex Weber".into(), "transcript".into()],
                snippet: Some("We booked the ferry tickets.".into()),
                timestamp_s: Some(75.0),
                score: 1.15,
            },
            AskCitation {
                asset_id: "img1".into(),
                media_type: "photo".into(),
                taken_at: Some(t2),
                place: Some("Port Vela".into()),
                people: vec!["Alex Weber".into()],
                reasons: vec!["person:Alex Weber".into(), "place:Spain".into()],
                snippet: None,
                timestamp_s: None,
                score: 0.95,
            },
        ];
        let related_people = vec![AskRelatedPerson {
            id: 2,
            name: "Sam Klein".into(),
            kind: "person".into(),
            shared_assets: 14,
            shared_events: 2,
            first_seen: Some(t1),
            last_seen: Some(t2),
            top_places: vec!["Port Vela".into()],
            score: 0.92,
        }];
        let related_events = vec![AskRelatedEvent {
            id: "ev_1".into(),
            title: "Port Vela Summer".into(),
            start_at: t1,
            end_at: t2,
            place: Some("Port Vela".into()),
            asset_count: 42,
            people: vec!["Alex Weber".into(), "Sam Klein".into()],
            summary: "8 days in Port Vela".into(),
            cover_asset_id: Some("img1".into()),
        }];

        let answer = synthesize_answer(&parsed, 2, &citations, &related_people, &related_events);
        assert!(answer.contains("Found 2 matching items (1 photo, 1 video)"));
        assert!(answer.contains("2024-07-10 to 2024-07-18"));
        assert!(answer.contains("Top places: Port Vela (2)."));
        assert!(answer.contains("Co-appearing people: Sam Klein (14 shared)."));
        assert!(answer.contains("Life events: Port Vela Summer (2024-07-10)."));
        assert!(answer.contains("Matched speech at 1:15: \"We booked the ferry tickets.\"."));
    }
}
