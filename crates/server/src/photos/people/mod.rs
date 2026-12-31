//! People: face clusters the ML worker builds, named and merged here.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{COLS, Columns, VISIBLE};
use crate::{ApiError, ApiResult, AppState, media};

mod faces;
mod tidy;

pub use faces::{face_crop, hide_faces, unassign_faces};
pub use tidy::tidy;

/// Unnamed clusters with fewer photos than this stay out of the list:
/// mostly strangers in the background and odd detections.
const MIN_UNNAMED_PHOTOS: i64 = 3;

#[derive(Deserialize, Default)]
pub struct ListQuery {
    /// true: the hidden people instead (to bring someone back)
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    library_index: bool,
}

/// Everyone with a visible photo, unnamed clusters only from
/// [`MIN_UNNAMED_PHOTOS`] on: named people first, then by how often they
/// appear. Pets are people of another kind. Hidden people only on request.
pub async fn list(
    State(app): State<AppState>,
    Query(q): Query<ListQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let c = app.pool.get().await?;
    let rows = c
        .query(
            &format!(
                "{SUMMARY}
                 WHERE p.merged_into IS NULL AND p.hidden = $2 AND {VISIBLE}
                 GROUP BY p.id
                 HAVING p.display_name IS NOT NULL OR count(DISTINCT f.asset_id) >= $1
                 ORDER BY (p.display_name IS NULL), photos DESC, p.id"
            ),
            &[&MIN_UNNAMED_PHOTOS, &q.hidden],
        )
        .await?;
    let people: Vec<Value> = rows.iter().map(person_json).collect();
    let mut payload = json!({ "people": people });
    if q.library_index && !q.hidden {
        let (groups, screenshots) = tokio::try_join!(
            c.query(include_str!("library_index.sql"), &[]),
            c.query(include_str!("screenshots.sql"), &[]),
        )?;
        let mut matches = serde_json::Map::new();
        let mut order = Vec::with_capacity(groups.len());
        for row in groups {
            let id: i64 = row.get(0);
            let assets: Vec<String> = row.get(1);
            order.push(id);
            matches.insert(id.to_string(), json!(assets));
        }
        payload["person_order"] = json!(order);
        payload["matches"] = Value::Object(matches);
        payload["screenshots"] = json!(
            screenshots
                .iter()
                .map(|r| r.get::<_, String>(0))
                .collect::<Vec<_>>()
        );
    }
    Ok(media::json_validated(&headers, &payload))
}

/// People as the lists show them ([`person_json`]): each with their faces
/// `f` and those faces' `assets`; the caller adds WHERE and GROUP BY p.id.
pub const SUMMARY: &str =
    "SELECT p.id, p.display_name, p.cover_face_id, count(DISTINCT f.asset_id) AS photos, p.kind
                           FROM persons p
                           JOIN faces f ON f.person_id = p.id
                           JOIN assets ON assets.id = f.asset_id";

pub fn person_json(r: &tokio_postgres::Row) -> Value {
    json!({
        "id": r.get::<_, i64>(0),
        "name": r.get::<_, Option<String>>(1),
        "cover_face": r.get::<_, Option<i64>>(2),
        "photos": r.get::<_, i64>(3),
        "count": r.get::<_, i64>(3),
        // 'person', or a species for a pet ('dog', 'cat', 'horse', 'bird')
        "kind": r.get::<_, String>(4),
    })
}

pub async fn assets(
    State(app): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let c = app.pool.get().await?;
    let person = c
        .query_opt(
            "SELECT display_name, cover_face_id, kind FROM persons WHERE id = $1",
            &[&id],
        )
        .await?
        .ok_or(ApiError::NotFound)?;
    let rows = c
        .query(
            &format!(
                "SELECT {COLS} FROM assets
                 WHERE {VISIBLE} AND EXISTS (SELECT 1 FROM faces f WHERE f.asset_id = assets.id AND f.person_id = $1)
                 ORDER BY assets.taken_at DESC NULLS LAST, assets.id"
            ),
            &[&id],
        )
        .await?;
    Ok(media::json_validated(
        &headers,
        &json!({
            "id": id,
            "name": person.get::<_, Option<String>>(0),
            "cover_face": person.get::<_, Option<i64>>(1),
            "kind": person.get::<_, String>(2),
            "assets": Columns::from_rows(&rows, app.cfg.tz),
        }),
    ))
}

#[derive(Deserialize)]
pub struct Update {
    /// "" clears the name
    name: Option<String>,
    /// must be one of this person's faces
    cover_face: Option<i64>,
    /// out of People, search and the info panel (or back)
    hidden: Option<bool>,
}

pub async fn update(
    State(app): State<AppState>,
    Path(id): Path<i64>,
    Json(b): Json<Update>,
) -> ApiResult<Json<Value>> {
    let c = app.pool.get().await?;
    let mut updated = 0;
    if let Some(name) = &b.name {
        let name = name.trim();
        if name.chars().count() > 200 {
            return Err(ApiError::BadRequest(
                "person name must be at most 200 characters",
            ));
        }
        let value = (!name.is_empty()).then_some(name);
        updated += c
            .execute(
                "UPDATE persons SET display_name = $2 WHERE id = $1",
                &[&id, &value],
            )
            .await?;
    }
    if let Some(hidden) = b.hidden {
        updated += c
            .execute(
                "UPDATE persons SET hidden = $2 WHERE id = $1",
                &[&id, &hidden],
            )
            .await?;
    }
    if let Some(face) = b.cover_face {
        updated += c
            .execute(
                "UPDATE persons SET cover_face_id = $2
                 WHERE id = $1 AND EXISTS (SELECT 1 FROM faces WHERE id = $2 AND person_id = $1)",
                &[&id, &face],
            )
            .await?;
    }
    if updated > 0 {
        crate::photos::search::invalidate_lexicon().await;
    }
    Ok(Json(json!({ "updated": updated })))
}

#[derive(Deserialize)]
pub struct Merge {
    into: i64,
}

/// Fold this person into another: the faces move, the graph edges follow,
/// and the survivor's centroid is recomputed from all its faces so future
/// photos of either cluster land on it.
pub async fn merge(
    State(app): State<AppState>,
    Path(id): Path<i64>,
    Json(b): Json<Merge>,
) -> ApiResult<Json<Value>> {
    if id == b.into {
        return Err(ApiError::BadRequest("cannot merge a person into itself"));
    }
    let mut c = app.pool.get().await?;
    let tx = c.transaction().await?;
    let both = tx
        .query(
            "SELECT id, kind, cover_face_id, display_name, coalesce(is_me, false) FROM persons
             WHERE id = ANY($1) AND merged_into IS NULL
             ORDER BY id FOR UPDATE",
            &[&vec![id, b.into]],
        )
        .await?;
    if both.len() != 2 {
        return Err(ApiError::NotFound);
    }
    let kind_a: String = both[0].get(1);
    let kind_b: String = both[1].get(1);
    if kind_a != kind_b {
        return Err(ApiError::BadRequest(
            "cannot merge a person with a different kind",
        ));
    }
    let source_row = both
        .iter()
        .find(|r| r.get::<_, i64>(0) == id)
        .ok_or(ApiError::NotFound)?;
    let source_cover: Option<i64> = source_row.get(2);
    let source_name: Option<String> = source_row.get(3);
    let source_is_me: bool = source_row.get(4);
    let moved = tx
        .execute(
            "UPDATE faces SET person_id = $2 WHERE person_id = $1",
            &[&id, &b.into],
        )
        .await?;
    tx.execute(
        "UPDATE faces SET vetoed = array_replace(vetoed, $1, $2) WHERE $1 = ANY(vetoed)",
        &[&id, &b.into],
    )
    .await?;
    tx.execute(
        "UPDATE faces SET vetoed = array_remove(vetoed, $1) WHERE person_id = $1 AND $1 = ANY(vetoed)",
        &[&b.into],
    )
    .await?;
    let (from, into) = (id.to_string(), b.into.to_string());
    tx.execute(
        "INSERT INTO edges (src_type, src_id, rel, dst_type, dst_id, confidence)
         SELECT src_type, src_id, rel, dst_type, $2, confidence FROM edges
         WHERE dst_type = 'person' AND dst_id = $1
         ON CONFLICT (src_type, src_id, rel, dst_type, dst_id)
         DO UPDATE SET confidence = GREATEST(edges.confidence, EXCLUDED.confidence)",
        &[&from, &into],
    )
    .await?;
    tx.execute(
        "DELETE FROM edges WHERE dst_type = 'person' AND dst_id = $1",
        &[&from],
    )
    .await?;
    tx.execute(
        "UPDATE persons SET merged_into = $2, is_me = false, centroid = NULL, look = NULL, face_count = 0, cover_face_id = NULL WHERE id = $1",
        &[&id, &b.into],
    )
    .await?;
    // the centroid of the current recognizer's faces (atlas-ml's
    // vision::refresh_people), an animal's mean look
    tx.execute(
        "UPDATE persons p
         SET face_count = c.n,
             display_name = coalesce(p.display_name, $3),
             is_me = coalesce(p.is_me, false) OR $4,
             cover_face_id = coalesce(p.cover_face_id, $2),
             centroid = coalesce(c.a, p.centroid),
             look = coalesce(c.l, p.look)
         FROM (SELECT count(*) AS n,
                      l2_normalize(avg(embedding) FILTER (WHERE model = 'adaface-ir101')) AS a,
                      l2_normalize(avg(look)) AS l
               FROM faces WHERE person_id = $1) c
         WHERE p.id = $1",
        &[&b.into, &source_cover, &source_name, &source_is_me],
    )
    .await?;
    tx.commit().await?;
    crate::photos::search::invalidate_lexicon().await;
    Ok(Json(json!({ "moved": moved })))
}
