//! A search naming nothing the library knows by name: its words against
//! filenames, years and the text in images, then what the photos look like.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};

use super::parse::Parsed;
use super::text::{caption_snippet, query_tag_tokens, text_pattern, transcript_snippet};
use super::vectors::Hit;
use super::{Embedding, RELATIVE_Z, SearchSnippets};
use crate::photos::{COLS, Columns, Item, VISIBLE};
use crate::{ApiResult, AppState, util};

/// A query counts as matching anything when one of its hits is at least
/// this similar to it ...
const CONFIDENT_SIMILARITY: f32 = 0.34;
/// ... and either its best hit stands out this far beyond what chance gives
/// the best of its kind ...
const CONFIDENT_MARGIN: f32 = 0.6;
/// ... or this many hits beat what about two unrelated assets of their kind
/// reach (`chance_tail`): a concept a large share of the library shows
/// ("selfie") has a wide spread and no single outlier, but many hits. Those
/// hits are what is then shown. Measured 2026-10-21 on a 2,100-asset sample
/// and on the first 3,300 assets of the library: 49 and 50 of 50 everyday
/// queries find results, 4 and 6 of 16 gibberish strings do too.
const CONFIDENT_COUNT: usize = 10;
const SEMANTIC_LIMIT: usize = 300;
const STRUCTURED_LIMIT: i64 = 2000;
const GRAPH_LIMIT: usize = 200;

/// A search naming nothing the library knows by name: its words against
/// names, filenames and the text in images, then what the photos look like.
pub(super) async fn open_search(
    app: &AppState,
    c: deadpool_postgres::Object,
    term: &str,
    parsed: &Parsed,
    embedding: Embedding,
    debug_scores: &mut Vec<f32>,
    snippets: &mut SearchSnippets,
) -> ApiResult<(Columns, &'static str)> {
    let like = format!("%{}%", util::like_escape(term));
    let query_text = parsed.text.clone().unwrap_or_else(|| term.to_string());
    let text_like = text_pattern(&query_text);
    let tag_tokens = query_tag_tokens(&query_text);
    let year_range: Option<(DateTime<Utc>, DateTime<Utc>)> = (term.len() == 4
        && term.chars().all(|ch| ch.is_ascii_digit()))
    .then(|| term.parse::<i32>().ok())
    .flatten()
    .and_then(|y| {
        let start = NaiveDate::from_ymd_opt(y, 1, 1)?.and_hms_opt(0, 0, 0)?;
        let end = NaiveDate::from_ymd_opt(y + 1, 1, 1)?.and_hms_opt(0, 0, 0)?;
        Some((start.and_utc(), end.and_utc()))
    });
    let year_start = year_range.map(|(s, _)| s);
    let year_end = year_range.map(|(_, e)| e);
    // ranked: text in the image, speech transcript, or VLM scene/document caption, then filename / year
    let structured_sql = format!(
        "WITH hits AS (
             -- whole names, places and albums are filters (parse.rs);
             -- a word that only begins one ('car' of Carla) is offered
             -- as a suggestion above the results, not as its photos
             SELECT t.asset_id AS id, 3 AS rank, FALSE AS from_transcript, FALSE AS from_caption
             FROM asset_text t WHERE lower(t.text) ~ $2
           UNION ALL
             SELECT tr.asset_id AS id, 3 AS rank, TRUE AS from_transcript, FALSE AS from_caption
             FROM asset_transcripts tr
             WHERE to_tsvector('simple', tr.text) @@ websearch_to_tsquery('simple', $5)
                OR tr.text ~* $2
                OR (char_length($5) >= 5 AND $5 <% tr.text)
           UNION ALL
             SELECT ac.asset_id AS id, 3 AS rank, FALSE AS from_transcript, TRUE AS from_caption
             FROM asset_captions ac
             WHERE to_tsvector('simple', asset_captions_fts_text(ac.caption, ac.tags)) @@ websearch_to_tsquery('simple', $5)
                OR ac.caption ~* $2
                OR (char_length($5) >= 5 AND $5 <% ac.caption)
                OR (cardinality($6::text[]) > 0 AND ac.tags @> $6)
                OR (char_length($5) > 0 AND ac.tags @> ARRAY[lower($5)]::text[])
           UNION ALL
             SELECT a.id, 4, FALSE, FALSE FROM assets a
             WHERE a.orig_name ILIKE $1
                OR ($3::timestamptz IS NOT NULL AND a.taken_at >= $3 AND a.taken_at < $4)
         ), best AS (
             SELECT id,
                    min(rank) AS rank,
                    bool_or(from_transcript) AS from_transcript,
                    bool_or(from_caption) AS from_caption
             FROM hits GROUP BY id
         )
         SELECT {COLS}, best.rank,
                CASE WHEN best.from_transcript THEN tr.text ELSE NULL END,
                CASE WHEN best.from_caption THEN ac.caption ELSE NULL END,
                CASE WHEN best.from_caption THEN ac.tags ELSE NULL END
         FROM assets
         JOIN best ON best.id = assets.id
         LEFT JOIN asset_transcripts tr ON tr.asset_id = assets.id
         LEFT JOIN asset_captions ac ON ac.asset_id = assets.id
         WHERE {VISIBLE}
         ORDER BY best.rank, assets.taken_at DESC NULLS LAST
         LIMIT {STRUCTURED_LIMIT}"
    );
    let graph_fut = async {
        if year_range.is_some() {
            Ok(Vec::new())
        } else {
            crate::graph::asset_ids_for_graph_query(&app.pool, &query_text, &[], GRAPH_LIMIT).await
        }
    };
    let structured_params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[
        &like,
        &text_like,
        &year_start,
        &year_end,
        &query_text,
        &tag_tokens,
    ];
    let structured_fut = c.query(&structured_sql, structured_params);
    let (rows_res, graph_res) = tokio::join!(structured_fut, graph_fut);
    let rows = rows_res?;
    let graph_hits = match graph_res {
        Ok(hits) => hits,
        Err(e) => {
            tracing::warn!("graph search query failed: {e:#}");
            Vec::new()
        }
    };
    // Release the DB connection before awaiting the ML HTTP call and vector scan.
    drop(c);

    let mut assets = Columns::default();
    let mut seen = HashSet::with_capacity(rows.len() + graph_hits.len());
    for row in &rows {
        let item = Item::from_row(row, app.cfg.tz);
        if let Some(tr_text) = row.get::<_, Option<String>>(10)
            && let Some(snippet) = transcript_snippet(&tr_text, &query_text)
        {
            snippets.transcript.insert(item.id.clone(), snippet);
        }
        if let Some(cap_text) = row.get::<_, Option<String>>(11) {
            let cap_tags = row.get::<_, Option<Vec<String>>>(12).unwrap_or_default();
            if let Some(snippet) = caption_snippet(&cap_text, &cap_tags, &query_text) {
                snippets.caption.insert(item.id.clone(), snippet);
            }
        }
        seen.insert(item.id.clone());
        assets.push(item);
        debug_scores.push(99.0);
    }

    // Graph hits (life events matching the query text) not already in structured results.
    let mut graph_wanted: Vec<(String, f32)> = Vec::new();
    for hit in graph_hits {
        if seen.insert(hit.asset_id.clone()) {
            graph_wanted.push((hit.asset_id, 50.0 + hit.score * 10.0));
        }
    }

    // a query that names a year outright is answered by those; what the photos
    // look like only adds noise behind hundreds of exact matches
    let mut semantic_wanted: Vec<(String, f32)> = Vec::new();
    let semantic = match embedding {
        None => "skipped",
        Some(embedding) if year_range.is_some() => {
            embedding.abort();
            "skipped"
        }
        Some(embedding) => match embedding.await {
            Ok(Ok(vector)) => {
                let hits = app
                    .ml
                    .vectors
                    .search(&app.pool, vector, SEMANTIC_LIMIT)
                    .await?;
                let confident = confident(&hits);
                // the best of each kind (stills and clips have their own scale)
                let mut best: Vec<(f32, f32)> = Vec::new();
                for h in &hits {
                    match best.iter_mut().find(|(kind, _)| *kind == h.chance_tail) {
                        Some((_, z)) => *z = z.max(h.z),
                        None => best.push((h.chance_tail, h.z)),
                    }
                }
                let bar = |h: &Hit| {
                    best.iter()
                        .find(|(kind, _)| *kind == h.chance_tail)
                        .map_or(f32::MAX, |(_, z)| z * RELATIVE_Z)
                };
                for h in &hits {
                    if confident && h.z >= h.chance_tail && h.z >= bar(h) && !seen.contains(&h.id) {
                        semantic_wanted.push((h.id.clone(), h.z));
                    }
                }
                "ok"
            }
            Ok(Err(e)) => {
                tracing::warn!("semantic search unavailable: {e:#}");
                "unavailable"
            }
            Err(_) => "unavailable",
        },
    };

    if !graph_wanted.is_empty() || !semantic_wanted.is_empty() {
        let ids: Vec<&str> = graph_wanted
            .iter()
            .chain(semantic_wanted.iter())
            .map(|(id, _)| id.as_str())
            .collect();
        let c = app.pool.get().await?;
        let found = c
            .query(
                &format!("SELECT {COLS} FROM assets WHERE id = ANY($1) AND {VISIBLE}"),
                &[&ids],
            )
            .await?;
        let mut by_id: HashMap<String, Item> = found
            .iter()
            .map(|r| Item::from_row(r, app.cfg.tz))
            .map(|i| (i.id.clone(), i))
            .collect();
        for (id, score) in graph_wanted.into_iter().chain(semantic_wanted) {
            if let Some(item) = by_id.remove(&id) {
                assets.push(item);
                debug_scores.push(score);
            }
        }
    }
    Ok((assets, semantic))
}

/// Whether a search's hits (best first) show it matches anything at all.
fn confident(hits: &[Hit]) -> bool {
    let outlier = hits
        .first()
        .is_some_and(|best| best.z >= best.chance_best + CONFIDENT_MARGIN);
    let many = hits.iter().filter(|h| h.z >= h.chance_tail).count() >= CONFIDENT_COUNT;
    hits.iter().any(|h| h.similarity >= CONFIDENT_SIMILARITY) && (outlier || many)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(z: f32, similarity: f32) -> Hit {
        Hit {
            id: String::new(),
            similarity,
            z,
            chance_best: 4.0,
            chance_tail: 3.5,
        }
    }

    #[test]
    fn a_match_is_an_outlier_or_many_hits_and_similar_enough() {
        // one clear outlier
        assert!(confident(&[hit(6.0, 0.45), hit(3.0, 0.3)]));
        // a broad concept: no outlier, but a dozen hits beyond chance
        assert!(confident(
            &(0..12).map(|_| hit(3.8, 0.44)).collect::<Vec<_>>()
        ));
        // a few hits beyond chance and no outlier: noise
        assert!(!confident(
            &(0..3).map(|_| hit(3.8, 0.44)).collect::<Vec<_>>()
        ));
        // an outlier nothing like the query
        assert!(!confident(&[hit(6.0, 0.30)]));
        assert!(!confident(&[]));
    }
}
