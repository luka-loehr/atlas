//! HTTP endpoints for the relationship and life graph:
//!
//!   GET  /v1/graph/stats        edge counts by rel, total life_events & person_connections
//!   GET  /v1/graph/person/{id}  top co_appears_with connections, top places, events, mentions
//!   GET  /v1/graph/events       paginated life events with cover asset, people, place, counts
//!   POST /v1/graph/rebuild      trigger full idempotent graph rebuild and return stats

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::REL_MENTIONS;
use super::builder;
use crate::photos::VISIBLE;
use crate::{ApiError, ApiResult, AppState};

const DEFAULT_EVENTS_LIMIT: i64 = 50;
const MAX_EVENTS_LIMIT: i64 = 200;
const PERSON_CONNECTIONS_LIMIT: i64 = 25;
const PERSON_PLACES_LIMIT: i64 = 15;
const PERSON_EVENTS_LIMIT: i64 = 50;
const PERSON_MENTIONS_LIMIT: i64 = 100;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/graph/stats", get(stats))
        .route("/graph/person/{id}", get(person_graph))
        .route("/graph/events", get(list_events))
        .route("/graph/rebuild", post(rebuild))
}

/// `GET /v1/graph/stats`
pub async fn stats(State(app): State<AppState>) -> ApiResult<Json<builder::GraphStats>> {
    let report = builder::fetch_stats(&app.pool).await?;
    Ok(Json(report))
}

/// `POST /v1/graph/rebuild`
pub async fn rebuild(State(app): State<AppState>) -> ApiResult<Json<builder::RebuildReport>> {
    let report = builder::rebuild_graph(&app.pool).await?;
    Ok(Json(report))
}

#[derive(Debug, Deserialize)]
pub struct EventsQuery {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PersonSummary {
    pub id: i64,
    pub name: Option<String>,
    pub cover_face: Option<i64>,
    pub kind: String,
}

/// Clamps `(limit, offset)` into safe pagination bounds.
pub(crate) fn clamp_pagination(limit: Option<i64>, offset: Option<i64>) -> (i64, i64) {
    let l = limit
        .unwrap_or(DEFAULT_EVENTS_LIMIT)
        .clamp(1, MAX_EVENTS_LIMIT);
    let o = offset.unwrap_or(0).max(0);
    (l, o)
}

/// `GET /v1/graph/events`
pub async fn list_events(
    State(app): State<AppState>,
    Query(q): Query<EventsQuery>,
) -> ApiResult<Json<Value>> {
    let (limit, offset) = clamp_pagination(q.limit, q.offset);
    let c = app.pool.get().await?;

    let list_params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&limit, &offset];
    let (total_row, rows) = tokio::try_join!(
        c.query_one("SELECT COUNT(*)::bigint FROM life_events", &[]),
        c.query(
            "SELECT le.id,
                    le.title,
                    le.start_at,
                    le.end_at,
                    le.place_id,
                    p.name AS place_name,
                    p.admin1 AS place_region,
                    p.cc AS place_country,
                    le.cover_asset_id,
                    le.asset_count,
                    le.people_ids,
                    le.summary,
                    le.updated_at
             FROM life_events le
             LEFT JOIN places p ON p.id::text = le.place_id
             ORDER BY le.start_at DESC, le.id ASC
             LIMIT $1 OFFSET $2",
            list_params,
        ),
    )?;
    let total: i64 = total_row.get(0);

    let mut all_people_ids: HashSet<i64> = HashSet::new();
    for row in &rows {
        let pids: Vec<i64> = row.get(10);
        all_people_ids.extend(pids);
    }

    let people_map = load_people_summaries(&c, &all_people_ids).await?;

    let events: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let pids: Vec<i64> = row.get(10);
            let people: Vec<&PersonSummary> =
                pids.iter().filter_map(|id| people_map.get(id)).collect();
            let place_id: Option<String> = row.get(4);
            let place_name: Option<String> = row.get(5);
            let place_region: Option<String> = row.get(6);
            let place_country: Option<String> = row.get(7);
            let place = place_id.as_ref().map(|pid| {
                json!({
                    "id": pid,
                    "name": place_name,
                    "region": place_region,
                    "country": place_country,
                })
            });
            json!({
                "id": row.get::<_, String>(0),
                "title": row.get::<_, String>(1),
                "start_at": row.get::<_, DateTime<Utc>>(2),
                "end_at": row.get::<_, DateTime<Utc>>(3),
                "place_id": place_id,
                "place": place,
                "cover_asset_id": row.get::<_, Option<String>>(8),
                "asset_count": row.get::<_, i32>(9),
                "people_ids": pids,
                "people": people,
                "summary": row.get::<_, String>(11),
                "updated_at": row.get::<_, DateTime<Utc>>(12),
            })
        })
        .collect();

    let has_more = offset.saturating_add(events.len() as i64) < total;
    Ok(Json(json!({
        "events": events,
        "total": total,
        "limit": limit,
        "offset": offset,
        "has_more": has_more,
    })))
}

/// `GET /v1/graph/person/{id}`
pub async fn person_graph(
    State(app): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let c = app.pool.get().await?;

    let person_row = c
        .query_opt(
            "SELECT id, display_name, cover_face_id, kind
             FROM persons
             WHERE id = $1 AND merged_into IS NULL",
            &[&id],
        )
        .await?
        .ok_or(ApiError::NotFound)?;

    let person = PersonSummary {
        id: person_row.get(0),
        name: person_row.get(1),
        cover_face: person_row.get(2),
        kind: person_row.get(3),
    };

    let place_sql = format!(
        "SELECT p.id, p.name, p.admin1, p.cc, COUNT(DISTINCT assets.id)::bigint AS photos
         FROM faces f
         JOIN assets ON assets.id = f.asset_id
         JOIN edges e
           ON e.src_type = 'asset'
          AND e.src_id = assets.id
          AND e.rel = 'taken_at'
          AND e.dst_type = 'place'
         JOIN places p ON p.id::text = e.dst_id
         WHERE f.person_id = $1 AND {VISIBLE}
         GROUP BY p.id
         ORDER BY photos DESC, p.name ASC NULLS LAST
         LIMIT $2"
    );
    let mention_sql = format!(
        "SELECT assets.id,
                assets.taken_at,
                COALESCE(e.confidence, 1.0)::real,
                e.props
         FROM edges e
         JOIN assets ON assets.id = e.src_id
         WHERE e.rel = $1
           AND e.src_type = 'asset'
           AND e.dst_type = 'person'
           AND e.dst_id = $2
           AND {VISIBLE}
         ORDER BY assets.taken_at DESC NULLS LAST, assets.id ASC
         LIMIT $3"
    );
    let person_id_text = id.to_string();
    let conn_params: &[&(dyn tokio_postgres::types::ToSql + Sync)] =
        &[&id, &PERSON_CONNECTIONS_LIMIT];
    let place_params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&id, &PERSON_PLACES_LIMIT];
    let event_params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&id, &PERSON_EVENTS_LIMIT];
    let mention_params: &[&(dyn tokio_postgres::types::ToSql + Sync)] =
        &[&REL_MENTIONS, &person_id_text, &PERSON_MENTIONS_LIMIT];

    // Run all 4 independent graph queries concurrently over the connection.
    let (conn_rows, place_rows, event_rows, mention_rows) = tokio::try_join!(
        // 1. Top co_appears_with connections from person_connections.
        c.query(
            "SELECT other.id,
                    other.display_name,
                    other.cover_face_id,
                    other.kind,
                    pc.shared_assets,
                    pc.shared_events,
                    pc.first_seen,
                    pc.last_seen,
                    pc.top_places,
                    pc.score
             FROM (
                 SELECT person_b AS other_id,
                        shared_assets, shared_events, first_seen, last_seen, top_places, score
                 FROM person_connections
                 WHERE person_a = $1
                 UNION ALL
                 SELECT person_a AS other_id,
                        shared_assets, shared_events, first_seen, last_seen, top_places, score
                 FROM person_connections
                 WHERE person_b = $1
             ) pc
             JOIN persons other ON other.id = pc.other_id AND other.merged_into IS NULL
             ORDER BY pc.score DESC, pc.shared_assets DESC, other.id ASC
             LIMIT $2",
            conn_params,
        ),
        // 2. Top places where this person appears.
        c.query(&place_sql, place_params),
        // 3. Life events involving this person.
        c.query(
            "SELECT le.id,
                    le.title,
                    le.start_at,
                    le.end_at,
                    le.place_id,
                    p.name AS place_name,
                    le.cover_asset_id,
                    le.asset_count,
                    le.people_ids,
                    le.summary
             FROM life_events le
             LEFT JOIN places p ON p.id::text = le.place_id
             WHERE le.people_ids @> ARRAY[$1]::bigint[]
             ORDER BY le.start_at DESC, le.id ASC
             LIMIT $2",
            event_params,
        ),
        // 4. Visible assets mentioning this person (OCR / transcript).
        c.query(&mention_sql, mention_params),
    )?;

    let connections: Vec<Value> = conn_rows
        .into_iter()
        .map(|r| {
            json!({
                "person": {
                    "id": r.get::<_, i64>(0),
                    "name": r.get::<_, Option<String>>(1),
                    "cover_face": r.get::<_, Option<i64>>(2),
                    "kind": r.get::<_, String>(3),
                },
                "shared_assets": r.get::<_, i32>(4),
                "shared_events": r.get::<_, i32>(5),
                "first_seen": r.get::<_, Option<DateTime<Utc>>>(6),
                "last_seen": r.get::<_, Option<DateTime<Utc>>>(7),
                "top_places": r.get::<_, Vec<String>>(8),
                "score": r.get::<_, f32>(9),
            })
        })
        .collect();

    let top_places: Vec<Value> = place_rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<_, i64>(0),
                "name": r.get::<_, Option<String>>(1),
                "region": r.get::<_, Option<String>>(2),
                "country": r.get::<_, Option<String>>(3),
                "photos": r.get::<_, i64>(4),
            })
        })
        .collect();

    let events: Vec<Value> = event_rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<_, String>(0),
                "title": r.get::<_, String>(1),
                "start_at": r.get::<_, DateTime<Utc>>(2),
                "end_at": r.get::<_, DateTime<Utc>>(3),
                "place_id": r.get::<_, Option<String>>(4),
                "place_name": r.get::<_, Option<String>>(5),
                "cover_asset_id": r.get::<_, Option<String>>(6),
                "asset_count": r.get::<_, i32>(7),
                "people_ids": r.get::<_, Vec<i64>>(8),
                "summary": r.get::<_, String>(9),
            })
        })
        .collect();

    let mentions: Vec<Value> = mention_rows
        .into_iter()
        .map(|r| {
            json!({
                "asset_id": r.get::<_, String>(0),
                "taken_at": r.get::<_, Option<DateTime<Utc>>>(1),
                "confidence": r.get::<_, f32>(2),
                "props": r.get::<_, Value>(3),
            })
        })
        .collect();

    Ok(Json(json!({
        "person": person,
        "connections": connections,
        "top_places": top_places,
        "events": events,
        "mentions": mentions,
    })))
}

async fn load_people_summaries(
    c: &deadpool_postgres::Object,
    ids: &HashSet<i64>,
) -> Result<HashMap<i64, PersonSummary>, tokio_postgres::Error> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let id_vec: Vec<i64> = ids.iter().copied().collect();
    let rows = c
        .query(
            "SELECT id, display_name, cover_face_id, kind
             FROM persons
             WHERE id = ANY($1) AND merged_into IS NULL",
            &[&id_vec],
        )
        .await?;
    let mut map = HashMap::with_capacity(rows.len());
    for row in rows {
        let id: i64 = row.get(0);
        map.insert(
            id,
            PersonSummary {
                id,
                name: row.get(1),
                cover_face: row.get(2),
                kind: row.get(3),
            },
        );
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_pagination_bounds_limit_and_offset() {
        assert_eq!(clamp_pagination(None, None), (DEFAULT_EVENTS_LIMIT, 0));
        assert_eq!(clamp_pagination(Some(0), Some(-10)), (1, 0));
        assert_eq!(
            clamp_pagination(Some(10_000), Some(40)),
            (MAX_EVENTS_LIMIT, 40)
        );
        assert_eq!(clamp_pagination(Some(25), Some(50)), (25, 50));
    }
}
