//! A search that names people, places, albums or times: all of them must
//! hold, and the text that is left ranks within them.

use std::collections::{HashMap, HashSet};

use super::dates::When;
use super::parse::Parsed;
use super::text::{caption_snippet, query_tag_tokens, text_pattern, transcript_snippet};
use super::{Embedding, RELATIVE_Z, SearchSnippets};
use crate::photos::{COLS, Columns, Item, VISIBLE};
use crate::{ApiResult, AppState};

/// Within what a search names ("alex at the beach"), an asset matches the
/// text when it stands out this far for it (z within its kind) ...
const FILTERED_TEXT_Z: f32 = 2.1;
/// ... and when none does, the closest few are shown.
const FILTERED_TEXT_FALLBACK: usize = 24;
const GRAPH_LIMIT: usize = 200;

/// What the search names, as people, places, albums and times, all of which
/// must hold; the text that is left ranks within them.
pub(super) async fn filtered(
    app: &AppState,
    c: deadpool_postgres::Object,
    parsed: &Parsed,
    person: Option<i64>,
    embedding: Embedding,
    debug_scores: &mut Vec<f32>,
    snippets: &mut SearchSnippets,
) -> ApiResult<(Columns, &'static str)> {
    use tokio_postgres::types::ToSql;
    let mut conditions: Vec<String> = vec![VISIBLE.to_string()];
    let mut params: Vec<Box<dyn ToSql + Sync + Send>> = Vec::new();
    let param = |value: Box<dyn ToSql + Sync + Send>,
                 params: &mut Vec<Box<dyn ToSql + Sync + Send>>| {
        params.push(value);
        format!("${}", params.len())
    };
    let people: Vec<i64> = parsed.people.iter().map(|p| p.0).collect();
    if let Some(id) = person {
        let p = param(Box::new(id), &mut params);
        conditions.push(format!(
            "EXISTS (SELECT 1 FROM faces f JOIN persons owner ON owner.id = f.person_id
             WHERE f.asset_id = assets.id AND f.person_id = {p}
               AND NOT owner.hidden AND owner.merged_into IS NULL)"
        ));
    }
    for id in &people {
        let p = param(Box::new(*id), &mut params);
        conditions.push(format!(
            "EXISTS (SELECT 1 FROM faces f WHERE f.asset_id = assets.id AND f.person_id = {p})"
        ));
    }
    for (_, places) in &parsed.places {
        let ids: Vec<String> = places.iter().map(i64::to_string).collect();
        let p = param(Box::new(ids), &mut params);
        conditions.push(format!(
            "EXISTS (SELECT 1 FROM edges e WHERE e.src_type = 'asset' AND e.src_id = assets.id
                     AND e.rel = 'taken_at' AND e.dst_type = 'place' AND e.dst_id = ANY({p}))"
        ));
    }
    for (id, _) in &parsed.albums {
        let p = param(Box::new(*id), &mut params);
        conditions.push(format!("EXISTS (SELECT 1 FROM album_assets aa WHERE aa.asset_id = assets.id AND aa.album_id = {p})"));
    }
    // local time: the capture time where it was taken
    let local = "(assets.taken_at + make_interval(secs => coalesce(assets.tz_offset_s, 0)))";
    match &parsed.when {
        Some(When::Range { from, to, .. }) => {
            let (f, t) = (
                param(Box::new(*from), &mut params),
                param(Box::new(*to), &mut params),
            );
            conditions.push(format!("{local}::date >= {f} AND {local}::date < {t}"));
        }
        Some(When::Months { months, .. }) => {
            let months: Vec<i32> = months.iter().map(|m| *m as i32).collect();
            let p = param(Box::new(months), &mut params);
            conditions.push(format!("extract(month FROM {local})::int = ANY({p})"));
        }
        None => {}
    }
    if parsed.videos {
        conditions.push("assets.type = 'video'".into());
    }
    // how prominent the people asked for are: the smallest of their faces
    // (as a share of the frame's width), less for every stranger beside them
    let prominence = if people.is_empty() {
        "0::real".to_string()
    } else {
        let p = param(Box::new(people.clone()), &mut params);
        format!(
            "(SELECT min(w) FROM (SELECT max(f.bbox[3] - f.bbox[1]) AS w FROM faces f
                                   WHERE f.asset_id = assets.id AND f.person_id = ANY({p}) GROUP BY f.person_id) x)
             / (1 + 0.15 * greatest(0, (SELECT count(*) FROM faces f JOIN persons q ON q.id = f.person_id
                                       WHERE f.asset_id = assets.id AND f.kind = 'person' AND NOT q.hidden) - {n}))",
            n = people.len()
        )
    };
    let sql = format!(
        "SELECT {COLS}, {prominence}::real FROM assets WHERE {} ORDER BY assets.taken_at DESC NULLS LAST LIMIT 20000",
        conditions.join(" AND ")
    );
    let refs: Vec<&(dyn ToSql + Sync)> = params
        .iter()
        .map(|p| p.as_ref() as &(dyn ToSql + Sync))
        .collect();

    // Run graph query (mentions, shared life events, event text matches) alongside the primary query.
    let graph_query_text = parsed
        .text
        .as_deref()
        .or_else(|| parsed.places.first().map(|(name, _)| name.as_str()))
        .unwrap_or("");
    let (rows_res, graph_res) = tokio::join!(
        c.query(&sql, &refs),
        crate::graph::search_boosts(&app.pool, &c, graph_query_text, &people, GRAPH_LIMIT),
    );
    let rows = rows_res?;
    let graph_hits = match graph_res {
        Ok(hits) => hits,
        Err(e) => {
            tracing::warn!("graph search query failed: {e:#}");
            Vec::new()
        }
    };

    let mut items: Vec<(Item, f32)> = rows
        .iter()
        .map(|r| {
            (
                Item::from_row(r, app.cfg.tz),
                r.get::<_, Option<f32>>(9).unwrap_or(0.0),
            )
        })
        .collect();

    let mut graph_scores: HashMap<String, f32> = HashMap::with_capacity(graph_hits.len());
    let mut existing_ids: HashSet<String> = items.iter().map(|(i, _)| i.id.clone()).collect();
    let mut extra_graph_ids: Vec<(String, f32)> = Vec::new();
    for hit in graph_hits {
        graph_scores.insert(hit.asset_id.clone(), hit.score);
        // Surface mentions (OCR/speech), shared multi-person events, and text-matched life events
        // that were not already in the strict face/place filter set.
        if person.is_none()
            && matches!(
                hit.reason.as_str(),
                "mentions" | "shared_event" | "life_event"
            )
            && existing_ids.insert(hit.asset_id.clone())
        {
            extra_graph_ids.push((hit.asset_id, hit.score));
        }
    }

    if !extra_graph_ids.is_empty() {
        let mut g_conds: Vec<String> = vec![VISIBLE.to_string(), "assets.id = ANY($1)".to_string()];
        let extra_ids_only: Vec<String> =
            extra_graph_ids.iter().map(|(id, _)| id.clone()).collect();
        let mut g_params: Vec<Box<dyn ToSql + Sync + Send>> = vec![Box::new(extra_ids_only)];
        let g_param = |value: Box<dyn ToSql + Sync + Send>,
                       params: &mut Vec<Box<dyn ToSql + Sync + Send>>| {
            params.push(value);
            format!("${}", params.len())
        };
        for (id, _) in &parsed.albums {
            let p = g_param(Box::new(*id), &mut g_params);
            g_conds.push(format!(
                "EXISTS (SELECT 1 FROM album_assets aa WHERE aa.asset_id = assets.id AND aa.album_id = {p})"
            ));
        }
        match &parsed.when {
            Some(When::Range { from, to, .. }) => {
                let (f, t) = (
                    g_param(Box::new(*from), &mut g_params),
                    g_param(Box::new(*to), &mut g_params),
                );
                g_conds.push(format!("{local}::date >= {f} AND {local}::date < {t}"));
            }
            Some(When::Months { months, .. }) => {
                let months: Vec<i32> = months.iter().map(|m| *m as i32).collect();
                let p = g_param(Box::new(months), &mut g_params);
                g_conds.push(format!("extract(month FROM {local})::int = ANY({p})"));
            }
            None => {}
        }
        if parsed.videos {
            g_conds.push("assets.type = 'video'".into());
        }
        let g_sql = format!("SELECT {COLS} FROM assets WHERE {}", g_conds.join(" AND "));
        let g_refs: Vec<&(dyn ToSql + Sync)> = g_params
            .iter()
            .map(|p| p.as_ref() as &(dyn ToSql + Sync))
            .collect();
        let extra_rows = c.query(&g_sql, &g_refs).await?;
        let mut extra_by_id: HashMap<String, Item> = extra_rows
            .iter()
            .map(|r| Item::from_row(r, app.cfg.tz))
            .map(|i| (i.id.clone(), i))
            .collect();
        for (id, score) in extra_graph_ids {
            if let Some(item) = extra_by_id.remove(&id) {
                items.push((item, score * 0.5));
            }
        }
    }

    let mut semantic = "skipped";
    if let (Some(text), Some(embedding)) = (&parsed.text, embedding) {
        // what the text says it shows: OCR text, speech transcripts, and VLM captions first, then the look
        let ids: Vec<String> = items.iter().map(|(i, _)| i.id.clone()).collect();
        let pattern = text_pattern(text);
        let tag_tokens = query_tag_tokens(text);
        let ocr_params: &[&(dyn ToSql + Sync)] = &[&ids, &pattern];
        let tr_params: &[&(dyn ToSql + Sync)] = &[&ids, &pattern, text];
        let cap_params: &[&(dyn ToSql + Sync)] = &[&ids, &pattern, text, &tag_tokens];
        let (ocr_rows, transcript_rows, caption_rows) = tokio::try_join!(
            c.query(
                "SELECT asset_id FROM asset_text WHERE asset_id = ANY($1) AND lower(text) ~ $2",
                ocr_params,
            ),
            c.query(
                "SELECT asset_id, text FROM asset_transcripts
                 WHERE asset_id = ANY($1)
                   AND (
                       to_tsvector('simple', text) @@ websearch_to_tsquery('simple', $3)
                       OR text ~* $2
                       OR (char_length($3) >= 5 AND $3 <% text)
                   )",
                tr_params,
            ),
            c.query(
                "SELECT asset_id, caption, tags FROM asset_captions
                 WHERE asset_id = ANY($1)
                   AND (
                       to_tsvector('simple', asset_captions_fts_text(caption, tags)) @@ websearch_to_tsquery('simple', $3)
                       OR caption ~* $2
                       OR (char_length($3) >= 5 AND $3 <% caption)
                       OR (cardinality($4::text[]) > 0 AND tags @> $4)
                       OR (char_length($3) > 0 AND tags @> ARRAY[lower($3)]::text[])
                   )",
                cap_params,
            ),
        )?;
        let mut reads: HashSet<String> = ocr_rows.iter().map(|r| r.get(0)).collect();
        let mut matched_transcripts: HashMap<String, String> =
            HashMap::with_capacity(transcript_rows.len());
        for row in &transcript_rows {
            let aid: String = row.get(0);
            let tr_text: String = row.get(1);
            reads.insert(aid.clone());
            if let Some(snippet) = transcript_snippet(&tr_text, text) {
                matched_transcripts.insert(aid, snippet);
            }
        }
        let mut matched_captions: HashMap<String, String> =
            HashMap::with_capacity(caption_rows.len());
        for row in &caption_rows {
            let aid: String = row.get(0);
            let cap_text: String = row.get(1);
            let cap_tags: Vec<String> = row.get(2);
            reads.insert(aid.clone());
            if let Some(snippet) = caption_snippet(&cap_text, &cap_tags, text) {
                matched_captions.insert(aid, snippet);
            }
        }
        // Release the DB connection before awaiting the ML HTTP call and vector scan.
        drop(c);
        let scores = match embedding.await {
            Ok(Ok(vector)) => {
                semantic = "ok";
                app.ml.vectors.scores(&app.pool, vector, ids).await?
            }
            Ok(Err(e)) => {
                tracing::warn!("semantic search unavailable: {e:#}");
                semantic = "unavailable";
                HashMap::new()
            }
            Err(_) => {
                semantic = "unavailable";
                HashMap::new()
            }
        };
        let z = |id: &str| {
            let base = scores.get(id).copied().unwrap_or(f32::MIN);
            let boost = graph_scores.get(id).copied().unwrap_or(0.0);
            if base == f32::MIN {
                if boost >= 0.80 {
                    FILTERED_TEXT_Z + boost
                } else {
                    f32::MIN
                }
            } else {
                base + boost * 1.5
            }
        };
        let is_graph_match = |id: &str| graph_scores.get(id).copied().unwrap_or(0.0) >= 0.80;
        let best = items.iter().map(|(i, _)| z(&i.id)).fold(f32::MIN, f32::max);
        let bar = FILTERED_TEXT_Z.max(best * RELATIVE_Z);
        let matching = items
            .iter()
            .filter(|(i, _)| reads.contains(&i.id) || is_graph_match(&i.id) || z(&i.id) >= bar)
            .count();
        items.sort_by(|a, b| {
            let (ra, rb) = (reads.contains(&a.0.id), reads.contains(&b.0.id));
            let (ga, gb) = (is_graph_match(&a.0.id), is_graph_match(&b.0.id));
            rb.cmp(&ra)
                .then(gb.cmp(&ga))
                .then(z(&b.0.id).total_cmp(&z(&a.0.id)))
        });
        // what matches; when nothing does, the closest few
        items.truncate(if matching > 0 {
            matching
        } else {
            FILTERED_TEXT_FALLBACK.min(items.len())
        });
        for (item, _) in &items {
            if let Some(snippet) = matched_transcripts.remove(&item.id) {
                snippets.transcript.insert(item.id.clone(), snippet);
            }
            if let Some(snippet) = matched_captions.remove(&item.id) {
                snippets.caption.insert(item.id.clone(), snippet);
            }
        }
        *debug_scores = items
            .iter()
            .map(|(i, _)| {
                if reads.contains(&i.id) {
                    99.0
                } else if let Some(&gs) = graph_scores.get(&i.id).filter(|&&s| s >= 0.80) {
                    50.0 + gs * 10.0
                } else {
                    z(&i.id)
                }
            })
            .collect();
    } else if !people.is_empty() {
        // the people asked for, the clearest photos of them first, boosted by graph affinity/mentions
        for (item, score) in &mut items {
            if let Some(&gs) = graph_scores.get(&item.id) {
                *score += gs * 0.5;
            }
        }
        items.sort_by(|a, b| b.1.total_cmp(&a.1));
        *debug_scores = items.iter().map(|(_, p)| *p).collect();
    }
    let mut assets = Columns::default();
    for (item, _) in items {
        assets.push(item);
    }
    Ok((assets, semantic))
}
