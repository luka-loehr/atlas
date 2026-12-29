//! Search: what the library knows by name (people, places, albums,
//! filenames, years) plus what the photos look like (semantic).
//!
//! The semantic half embeds the query with the same model the assets were
//! embedded with (atlas-ml, on the GPU) and scans every asset vector exactly.
//! When atlas-ml is not running the response says so in `semantic` instead
//! of quietly returning less.
//!
//!   parse.rs     which words name someone, somewhere, some time (dates.rs)
//!   lexicon.rs   everything the library knows by name
//!   filtered.rs  a search that names something: those, ranked by the rest
//!   open.rs      a search that names nothing: words, text in images, look
//!   ml.rs        the query embeddings, from atlas-ml
//!   vectors.rs   every asset vector, scanned exactly

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use serde::Deserialize;
use serde_json::{Value, json};

use super::people::{self, person_json};
use super::places::{self, place_json};
use super::{Columns, VISIBLE};
use crate::{ApiResult, AppState, util};

mod dates;
mod filtered;
pub(crate) mod lexicon;
mod ml;
mod open;
pub(crate) mod parse;
mod text;
pub mod vectors;

pub use ml::Ml;
use vectors::{DIM, Questions};

pub(crate) async fn invalidate_lexicon() {
    lexicon::invalidate().await;
}

/// Results are shown in time, not by score, so what is shown must all be
/// good: a hit is kept when it reaches this share of the best hit's z (of its
/// kind). Embedding scores have heavy tails: the chance threshold alone let
/// every everyday query fill all 300 places, and in time order the weak
/// ones (a beach without a dog for "dog on the beach") came first.
const RELATIVE_Z: f32 = 0.65;

/// The search screen opened: load the model now, so the first query does not
/// wait for it, and bring the vector matrix up to date.
pub async fn warm(State(app): State<AppState>) -> Json<Value> {
    let ready = app.ml.warm().await;
    let vectors = app.ml.vectors.clone();
    let pool = app.pool.clone();
    tokio::spawn(async move {
        let probe = Arc::new(Questions {
            still: vec![0f32; DIM],
            clip: vec![0f32; DIM],
        });
        let _ = vectors.search(&pool, probe, 1).await;
    });
    Json(json!({ "semantic": ready }))
}

#[derive(Deserialize)]
pub struct SearchQuery {
    pub q: String,
    pub person: Option<i64>,
    /// add each result's score (`scores`): for tuning the thresholds
    #[serde(default)]
    pub debug: bool,
}

pub async fn search(
    State(app): State<AppState>,
    Query(query): Query<SearchQuery>,
) -> ApiResult<Json<Value>> {
    let term = query.q.trim().to_string();
    if term.is_empty() {
        return Ok(Json(json!({
            "assets": Columns::default(), "people": [], "places": [], "albums": [], "semantic": "skipped",
            "understood": [],
        })));
    }
    if term.chars().count() > 512 {
        return Err(crate::ApiError::BadRequest("query is too long"));
    }
    let lexicon = lexicon::cached(&app.pool).await?;
    let today = chrono::Utc::now().with_timezone(&app.cfg.tz).date_naive();
    let parsed = parse::parse(&term, &lexicon, today);

    // the text's embedding runs alongside the database work
    let embedding = parsed.text.clone().map(|text| {
        let app = app.clone();
        tokio::spawn(async move { app.ml.embed_text(&text).await })
    });

    // suggestions: whoever and wherever the words begin to name
    let like = format!("%{}%", util::like_escape(&term));
    let country = lexicon::country_code(&term);
    let people_regex = format!(r"\m{}", text::regex_escape(&term.to_lowercase()));
    let parsed_people_ids: Vec<i64> = parsed.people.iter().map(|p| p.0).collect();
    let mut matched_people_ids = parsed_people_ids.clone();
    let query_tokens = parse::words(&term);
    let mut token_hits: Vec<(i64, i64)> = lexicon
        .people
        .iter()
        .filter(|p| {
            !matched_people_ids.contains(&p.id)
                && query_tokens
                    .iter()
                    .any(|t| parse::person_matches_token(&p.name, t))
        })
        .map(|p| (p.photos, p.id))
        .collect();
    token_hits.sort_by_key(|&(photos, _)| std::cmp::Reverse(photos));
    for (_, id) in token_hits.into_iter().take(8) {
        matched_people_ids.push(id);
    }
    let parsed_place_ids: Vec<i64> = parsed
        .places
        .iter()
        .flat_map(|(_, ids)| ids.iter().copied())
        .collect();
    let parsed_album_ids: Vec<i64> = parsed.albums.iter().map(|(id, _)| *id).collect();
    let people_sql = format!(
        "{people}
         WHERE p.merged_into IS NULL AND NOT p.hidden AND (p.display_name ~* $1 OR p.id = ANY($2)) AND {VISIBLE}
         GROUP BY p.id ORDER BY (p.id = ANY($3)) DESC, photos DESC LIMIT 8",
        people = people::SUMMARY
    );
    let place_sql = format!(
        "{places}
         WHERE (p.name ILIKE $1 OR p.admin1 ILIKE $1 OR ($2::text IS NOT NULL AND p.cc = $2) OR p.id = ANY($3)) AND {VISIBLE}
         GROUP BY p.id ORDER BY (p.id = ANY($3)) DESC, count(*) DESC LIMIT 8",
        places = places::SUMMARY
    );
    let album_sql = format!(
        "SELECT a.id, a.title, count(assets.id),
                (array_agg(assets.id ORDER BY assets.taken_at DESC NULLS LAST))[1]
         FROM albums a
         LEFT JOIN album_assets aa ON aa.album_id = a.id
         LEFT JOIN assets ON assets.id = aa.asset_id AND {VISIBLE}
         WHERE a.title ILIKE $1 OR a.id = ANY($2)
         GROUP BY a.id ORDER BY (a.id = ANY($2)) DESC, count(assets.id) DESC LIMIT 8"
    );
    let c = app.pool.get().await?;
    let people_params: &[&(dyn tokio_postgres::types::ToSql + Sync)] =
        &[&people_regex, &matched_people_ids, &parsed_people_ids];
    let place_params: &[&(dyn tokio_postgres::types::ToSql + Sync)] =
        &[&like, &country, &parsed_place_ids];
    let album_params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&like, &parsed_album_ids];
    let (people_rows, place_rows, album_rows) = tokio::try_join!(
        c.query(&people_sql, people_params),
        c.query(&place_sql, place_params),
        c.query(&album_sql, album_params),
    )?;

    let mut scores: Vec<f32> = Vec::new();
    let mut snippets = SearchSnippets::default();
    let (mut assets, semantic) = if parsed.has_filters() || query.person.is_some() {
        filtered::filtered(
            &app,
            c,
            &parsed,
            query.person,
            embedding,
            &mut scores,
            &mut snippets,
        )
        .await?
    } else {
        open::open_search(
            &app,
            c,
            &term,
            &parsed,
            embedding,
            &mut scores,
            &mut snippets,
        )
        .await?
    };
    // relevance decides what is found; it is shown in time, newest first,
    // like the library itself
    let order = assets.sort_newest_first();
    if scores.len() == order.len() {
        scores = order.iter().map(|&i| scores[i]).collect();
    }

    let mut payload = json!({
        "assets": assets,
        "people": people_rows.iter().map(person_json).collect::<Vec<_>>(),
        "places": place_rows.iter().map(place_json).collect::<Vec<_>>(),
        "albums": album_rows.iter().map(|r| json!({
            "id": r.get::<_, i64>(0), "title": r.get::<_, String>(1),
            "count": r.get::<_, i64>(2), "cover": r.get::<_, Option<String>>(3),
        })).collect::<Vec<_>>(),
        "semantic": semantic,
        "understood": understood(&parsed),
        "scores": if query.debug { json!(scores) } else { Value::Null },
    });
    if !snippets.transcript.is_empty() {
        payload["transcript_snippets"] = json!(snippets.transcript);
    }
    if !snippets.caption.is_empty() {
        payload["caption_snippets"] = json!(snippets.caption);
    }

    Ok(Json(payload))
}

/// How the search was read, part by part, for the apps to show as tokens.
fn understood(parsed: &parse::Parsed) -> Vec<Value> {
    let mut parts = Vec::new();
    for (id, name, kind) in &parsed.people {
        parts.push(json!({ "kind": if kind == "person" { "person" } else { "pet" }, "id": id, "label": name }));
    }
    for (name, _) in &parsed.places {
        parts.push(json!({ "kind": "place", "label": name }));
    }
    for (id, title) in &parsed.albums {
        parts.push(json!({ "kind": "album", "id": id, "label": title }));
    }
    if let Some(when) = &parsed.when {
        parts.push(json!({ "kind": "date", "label": when.label() }));
    }
    if parsed.videos {
        parts.push(json!({ "kind": "media", "label": "Videos" }));
    }
    if let Some(text) = &parsed.text {
        parts.push(json!({ "kind": "text", "label": text }));
    }
    parts
}

type Embedding = Option<tokio::task::JoinHandle<anyhow::Result<Arc<Questions>>>>;

#[derive(Default)]
pub(super) struct SearchSnippets {
    pub transcript: HashMap<String, String>,
    pub caption: HashMap<String, String>,
}
