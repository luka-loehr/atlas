//! Relationship and life graph engine: builds cross-domain edges
//! (`co_appears_with`, `mentions`, `in_event`, `near_duplicate`), clusters
//! chronological `life_events`, maintains `person_connections`, and exposes
//! read/rebuild HTTP endpoints plus a search boost helper.

pub mod builder;
pub mod routes;

use std::collections::HashMap;

use anyhow::Result;
use deadpool_postgres::Pool;
use serde::Serialize;

use crate::photos::VISIBLE;
use crate::util;

pub use builder::{GraphStats, RebuildReport, rebuild_graph};
pub use routes::routes;

pub const REL_CO_APPEARS: &str = "co_appears_with";
pub const REL_MENTIONS: &str = "mentions";
pub const REL_IN_EVENT: &str = "in_event";
pub const REL_NEAR_DUPLICATE: &str = "near_duplicate";

/// One asset surfaced by a graph query, with a normalized boost score in `(0, 1]`
/// and the primary graph signal that matched it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GraphAssetHit {
    pub asset_id: String,
    pub score: f32,
    pub reason: String,
}

/// Pure helper that merges a candidate `(asset_id, score, reason)` into an
/// accumulator map, keeping the strongest signal and applying a small bonus
/// when multiple independent graph signals agree on the same asset.
pub(crate) fn merge_graph_hit(
    acc: &mut HashMap<String, (f32, &'static str)>,
    asset_id: String,
    score: f32,
    reason: &'static str,
) {
    let clamped = score.clamp(0.0, 1.0);
    if clamped <= 0.0 {
        return;
    }
    acc.entry(asset_id)
        .and_modify(|(existing_score, existing_reason)| {
            if clamped > *existing_score {
                *existing_reason = reason;
            }
            // Multiple independent graph signals reinforce each other slightly,
            // capped at 1.0.
            let combined = existing_score.max(clamped) + 0.1 * existing_score.min(clamped);
            *existing_score = combined.min(1.0);
        })
        .or_insert((clamped, reason));
}

/// Returns ranked visible asset IDs from the life graph that match a search
/// query's parsed `person_ids` and/or `query_text` (via `mentions` edges,
/// shared `life_events`, and event title/summary matches).
///
/// Designed to be called directly from `/v1/search` to boost results
/// with relationship and event context.
pub async fn asset_ids_for_graph_query(
    pool: &Pool,
    query_text: &str,
    person_ids: &[i64],
    limit: usize,
) -> Result<Vec<GraphAssetHit>> {
    let trimmed = query_text.trim();
    if limit == 0 || (trimmed.is_empty() && person_ids.is_empty()) {
        return Ok(Vec::new());
    }

    let c = pool.get().await?;
    graph_hits(&c, trimmed, person_ids, limit).await
}

/// Run in parallel with the structured search when a spare client is
/// available. Under load, pipeline on the active client instead of waiting
/// for another search to release a client it is still using.
pub(crate) async fn search_boosts(
    pool: &Pool,
    active: &deadpool_postgres::Object,
    query_text: &str,
    person_ids: &[i64],
    limit: usize,
) -> Result<Vec<GraphAssetHit>> {
    let trimmed = query_text.trim();
    if limit == 0 || (trimmed.is_empty() && person_ids.is_empty()) {
        return Ok(Vec::new());
    }
    let mut timeouts = pool.timeouts();
    timeouts.wait = Some(std::time::Duration::ZERO);
    let spare = pool.timeout_get(&timeouts).await.ok();
    graph_hits(spare.as_ref().unwrap_or(active), trimmed, person_ids, limit).await
}

async fn graph_hits(
    c: &deadpool_postgres::Object,
    trimmed: &str,
    person_ids: &[i64],
    limit: usize,
) -> Result<Vec<GraphAssetHit>> {
    let sql_limit = limit.min(500) as i64;
    let mut scores: HashMap<String, (f32, &'static str)> = HashMap::new();

    let has_people = !person_ids.is_empty();
    let has_multi_people = person_ids.len() >= 2;
    let has_text = trimmed.chars().count() >= 2;

    let person_id_strings: Vec<String> = if has_people {
        person_ids.iter().map(i64::to_string).collect()
    } else {
        Vec::new()
    };
    let like = if has_text {
        format!("%{}%", util::like_escape(trimmed))
    } else {
        String::new()
    };

    let mention_sql = format!(
        "SELECT e.src_id, COALESCE(e.confidence, 1.0)::real
         FROM edges e
         JOIN assets ON assets.id = e.src_id
         WHERE e.rel = $1
           AND e.src_type = 'asset'
           AND e.dst_type = 'person'
           AND e.dst_id = ANY($2)
           AND {VISIBLE}
         ORDER BY COALESCE(e.confidence, 1.0) DESC, assets.taken_at DESC NULLS LAST
         LIMIT $3"
    );
    let shared_event_sql = format!(
        "SELECT e.src_id
         FROM life_events le
         JOIN edges e
           ON e.rel = $1
          AND e.src_type = 'asset'
          AND e.dst_type = 'event'
          AND e.dst_id = le.id
         JOIN assets ON assets.id = e.src_id
         WHERE le.people_ids @> $2
           AND {VISIBLE}
         ORDER BY le.start_at DESC, assets.taken_at DESC NULLS LAST
         LIMIT $3"
    );
    let person_event_sql = format!(
        "SELECT e.src_id
         FROM life_events le
         JOIN edges e
           ON e.rel = $1
          AND e.src_type = 'asset'
          AND e.dst_type = 'event'
          AND e.dst_id = le.id
         JOIN assets ON assets.id = e.src_id
         WHERE le.people_ids && $2
           AND {VISIBLE}
         ORDER BY le.start_at DESC, assets.taken_at DESC NULLS LAST
         LIMIT $3"
    );
    let event_text_sql = format!(
        "SELECT e.src_id
         FROM life_events le
         JOIN edges e
           ON e.rel = $1
          AND e.src_type = 'asset'
          AND e.dst_type = 'event'
          AND e.dst_id = le.id
         JOIN assets ON assets.id = e.src_id
         WHERE (le.title ILIKE $2 ESCAPE '\\' OR le.summary ILIKE $2 ESCAPE '\\')
           AND {VISIBLE}
         ORDER BY le.start_at DESC, assets.taken_at DESC NULLS LAST
         LIMIT $3"
    );

    let mention_fut = async {
        if !has_people {
            return Ok(Vec::new());
        }
        c.query(
            &mention_sql,
            &[&REL_MENTIONS, &person_id_strings, &sql_limit],
        )
        .await
    };
    let shared_event_fut = async {
        if !has_multi_people {
            return Ok(Vec::new());
        }
        c.query(&shared_event_sql, &[&REL_IN_EVENT, &person_ids, &sql_limit])
            .await
    };
    let person_event_fut = async {
        if !has_people {
            return Ok(Vec::new());
        }
        c.query(&person_event_sql, &[&REL_IN_EVENT, &person_ids, &sql_limit])
            .await
    };
    let event_text_fut = async {
        if !has_text {
            return Ok(Vec::new());
        }
        c.query(&event_text_sql, &[&REL_IN_EVENT, &like, &sql_limit])
            .await
    };

    let (mention_rows, shared_event_rows, person_event_rows, event_text_rows) = tokio::try_join!(
        mention_fut,
        shared_event_fut,
        person_event_fut,
        event_text_fut
    )?;

    // 1. Assets mentioning any of the queried people (OCR / transcript).
    for row in mention_rows {
        let asset_id: String = row.get(0);
        let conf: f32 = row.get(1);
        merge_graph_hit(
            &mut scores,
            asset_id,
            0.95 * conf.clamp(0.5, 1.0),
            "mentions",
        );
    }

    // 2. If 2+ people are queried, boost assets in life events containing all of them.
    for row in shared_event_rows {
        merge_graph_hit(&mut scores, row.get(0), 0.90, "shared_event");
    }

    // 3. Assets in life events involving any of the queried people.
    for row in person_event_rows {
        merge_graph_hit(&mut scores, row.get(0), 0.55, "person_event");
    }

    // 4. Life events whose title or summary matches the query text.
    for row in event_text_rows {
        merge_graph_hit(&mut scores, row.get(0), 0.85, "life_event");
    }

    let mut hits: Vec<GraphAssetHit> = scores
        .into_iter()
        .map(|(asset_id, (score, reason))| GraphAssetHit {
            asset_id,
            score,
            reason: reason.to_string(),
        })
        .collect();

    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.asset_id.cmp(&b.asset_id))
    });
    hits.truncate(limit);
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_graph_hit_reinforces_multiple_signals_and_caps_at_one() {
        let mut acc = HashMap::new();
        merge_graph_hit(&mut acc, "asset_1".into(), 0.55, "person_event");
        assert_eq!(acc["asset_1"].1, "person_event");

        merge_graph_hit(&mut acc, "asset_1".into(), 0.95, "mentions");
        let (score, reason) = acc["asset_1"];
        assert_eq!(reason, "mentions");
        assert!(score > 0.95 && score <= 1.0);
    }

    #[test]
    fn merge_graph_hit_ignores_non_positive_scores() {
        let mut acc = HashMap::new();
        merge_graph_hit(&mut acc, "asset_0".into(), 0.0, "mentions");
        merge_graph_hit(&mut acc, "asset_neg".into(), -0.5, "mentions");
        assert!(acc.is_empty());
    }
}
