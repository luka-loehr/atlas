//! Developer-friendly structured Media & AI Search REST API (`/v1/media/*`),
//! exposing semantic embeddings (`wemm2b`), people/face recognition, pet recognition,
//! OCR text, places, and visual similarity in clean typed JSON objects linked
//! directly to the `media` S3 bucket.

use std::collections::HashMap;

use atlas_common::models::{MediaPersonRef, MediaSearchItem, MediaSearchResponse, MediaUrls};
use axum::Json;
use axum::extract::{Path, Query, State};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use super::VISIBLE;
use super::search::{SearchQuery, search};
use crate::{ApiError, ApiResult, App, AppState, util};

#[derive(Deserialize, Default)]
pub struct DeveloperSearchQuery {
    #[serde(default, alias = "query")]
    pub q: String,
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: i64,
    pub person: Option<String>,
    #[serde(alias = "fromDate")]
    pub from_date: Option<NaiveDate>,
    #[serde(alias = "toDate")]
    pub to_date: Option<NaiveDate>,
    #[serde(alias = "personId")]
    pub person_id: Option<i64>,
    #[serde(alias = "mediaType")]
    pub media_type: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct SimilarQuery {
    pub limit: Option<usize>,
}

fn urls_for(id: &str, key: &str) -> MediaUrls {
    MediaUrls {
        original: format!("/v1/assets/{id}/original"),
        thumb_512: format!("/v1/assets/{id}/thumb/512"),
        thumb_2048: format!("/v1/assets/{id}/thumb/2048"),
        tile: format!("/v1/assets/{id}/tile"),
        s3: format!("/s3/media/{key}"),
    }
}

/// Hydrates an ordered list of `(asset_id, optional_score)` into rich [`MediaSearchItem`]s
/// in two concurrent batched Postgres queries (zero N+1 queries!).
/// When `visible_only` is true, archived, trashed, and locked assets are excluded.
pub async fn hydrate_media_items(
    app: &App,
    ordered_ids: &[(String, Option<f32>)],
    visible_only: bool,
) -> ApiResult<Vec<MediaSearchItem>> {
    if ordered_ids.is_empty() {
        return Ok(vec![]);
    }
    let ids: Vec<String> = ordered_ids.iter().map(|(id, _)| id.clone()).collect();
    let c = app.pool.get().await?;

    let vis_clause = if visible_only {
        " AND NOT a.archived AND a.trashed_at IS NULL AND NOT a.locked"
    } else {
        ""
    };
    let asset_sql = format!(
        "SELECT a.id, a.type, a.taken_at, a.width, a.height, a.duration_s, a.size_bytes,
                coalesce(a.favorite, false), a.camera, a.orig_path,
                o.key,
                pl.name AS place_name,
                at.text AS ocr_text
           FROM assets a
           LEFT JOIN LATERAL (
               SELECT key FROM objects
                WHERE bucket = 'media' AND asset_id = a.id AND trashed_at IS NULL
                LIMIT 1
           ) o ON TRUE
           LEFT JOIN LATERAL (
               SELECT p.name FROM edges e
                 JOIN places p ON p.id::text = e.dst_id
                WHERE e.src_type = 'asset' AND e.src_id = a.id
                  AND e.rel = 'taken_at' AND e.dst_type = 'place'
                LIMIT 1
           ) pl ON TRUE
           LEFT JOIN asset_text at ON at.asset_id = a.id
          WHERE a.id = ANY($1){vis_clause}"
    );
    let id_params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&ids];
    let (asset_rows, people_rows) = tokio::try_join!(
        c.query(&asset_sql, id_params),
        c.query(
            "SELECT DISTINCT f.asset_id, p.id, p.display_name, p.kind
               FROM faces f
               JOIN persons p ON p.id = f.person_id
              WHERE f.asset_id = ANY($1)
                AND NOT p.hidden
                AND p.merged_into IS NULL
              ORDER BY f.asset_id, p.id",
            id_params,
        ),
    )?;
    drop(c);

    let mut people_by_asset: HashMap<String, Vec<MediaPersonRef>> = HashMap::new();
    for r in people_rows {
        let aid: String = r.get(0);
        people_by_asset
            .entry(aid)
            .or_default()
            .push(MediaPersonRef {
                id: r.get(1),
                name: r.get(2),
                kind: r.get(3),
            });
    }

    let mut by_id: HashMap<String, MediaSearchItem> = HashMap::with_capacity(asset_rows.len());
    for r in asset_rows {
        let id: String = r.get(0);
        let media_type: String = r.get(1);
        let taken_at: Option<chrono::DateTime<chrono::Utc>> = r.get(2);
        let orig_path: String = r.get(9);
        let obj_key: Option<String> = r.get(10);
        let fallback_ext = util::lower_ext(&orig_path);
        let ext = if fallback_ext.is_empty() {
            if media_type == "video" { "mp4" } else { "jpg" }
        } else {
            fallback_ext.as_str()
        };
        let key = obj_key.unwrap_or_else(|| {
            let month = taken_at
                .map(|t| t.format("%Y/%m").to_string())
                .unwrap_or_else(|| "0000/00".into());
            format!("{month}/{id}.{ext}")
        });
        let urls = urls_for(&id, &key);
        let people = people_by_asset.remove(&id).unwrap_or_default();

        by_id.insert(
            id.clone(),
            MediaSearchItem {
                id,
                bucket: "media".into(),
                key,
                media_type,
                taken_at,
                width: r.get(3),
                height: r.get(4),
                duration_s: r.get(5),
                size_bytes: r.get(6),
                favorite: r.get(7),
                camera: r.get(8),
                place: r.get(11),
                people,
                ocr_text: r.get(12),
                transcript_snippet: None,
                caption_snippet: None,
                score: None,
                urls,
            },
        );
    }

    let mut out = Vec::with_capacity(ordered_ids.len());
    for (id, score) in ordered_ids {
        if let Some(mut item) = by_id.remove(id) {
            item.score = *score;
            out.push(item);
        }
    }
    Ok(out)
}

#[derive(Serialize)]
pub struct MediaPage {
    query: String,
    semantic: String,
    total: usize,
    items: Vec<PageItem>,
    #[serde(rename = "nextOffset", skip_serializing_if = "Option::is_none")]
    next_offset: Option<i64>,
}

#[derive(Serialize)]
struct PageItem {
    #[serde(flatten)]
    item: MediaSearchItem,
    #[serde(rename = "takenAt")]
    taken_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl DeveloperSearchQuery {
    fn validate(&self) -> ApiResult<()> {
        if self.offset < 0 || self.from_date.zip(self.to_date).is_some_and(|(a, b)| a > b) {
            return Err(ApiError::BadRequest("invalid offset or date range"));
        }
        if self
            .person
            .as_ref()
            .is_some_and(|person| person.trim().is_empty() || self.person_id.is_some())
        {
            return Err(ApiError::BadRequest(
                "supply one nonempty person or person_id",
            ));
        }
        Ok(())
    }
}

/// Apply structured filters before pagination, preserving relevance for text searches.
pub async fn media_search(
    State(app): State<AppState>,
    Query(q): Query<DeveloperSearchQuery>,
) -> ApiResult<Json<MediaPage>> {
    q.validate()?;
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let term = q.q.trim().to_owned();
    let pid = match q.person.as_deref().map(str::trim) {
        None => q.person_id,
        Some(name) => match name.parse::<i64>() {
            Ok(id) => Some(id),
            Err(_) => {
                let matches = app
                    .pool
                    .get()
                    .await?
                    .query(
                        "SELECT id, is_me IS TRUE FROM persons
                          WHERE NOT hidden AND merged_into IS NULL
                            AND lower(normalize(btrim(display_name)))=lower(normalize($1))
                          ORDER BY (is_me IS TRUE) DESC, id LIMIT 2",
                        &[&name],
                    )
                    .await?;
                match matches.as_slice() {
                    [] => {
                        return Ok(Json(MediaPage {
                            query: term,
                            semantic: "filtered".into(),
                            total: 0,
                            items: vec![],
                            next_offset: None,
                        }));
                    }
                    [row] => Some(row.get::<_, i64>(0)),
                    [first, second] if first.get::<_, bool>(1) && !second.get::<_, bool>(1) => {
                        Some(first.get::<_, i64>(0))
                    }
                    _ => return Err(ApiError::BadRequest("ambiguous person name, use person_id")),
                }
            }
        },
    };
    let raw = if term.is_empty() {
        serde_json::json!({"semantic":"filtered"})
    } else {
        search(
            State(app.clone()),
            Query(SearchQuery {
                q: term.clone(),
                person: None,
                debug: true,
            }),
        )
        .await?
        .0
    };
    let semantic = raw["semantic"].as_str().unwrap_or("unknown").to_string();
    let ranked: Option<Vec<&str>> = (!term.is_empty()).then(|| {
        raw["assets"]["id"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .collect()
    });
    let scores: HashMap<_, _> = ranked
        .iter()
        .flatten()
        .copied()
        .zip(
            raw["scores"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|v| v.as_f64().map(|s| s as f32)),
        )
        .collect();
    let c = app.pool.get().await?;
    let sql = format!(
        "SELECT assets.id FROM assets
         WHERE {VISIBLE}
           AND ($1::bigint IS NULL OR EXISTS (
               SELECT 1 FROM faces f JOIN persons p ON p.id=f.person_id
               WHERE f.asset_id=assets.id AND p.id=$1 AND NOT p.hidden AND p.merged_into IS NULL))
           AND ($2::text IS NULL OR assets.type=$2)
           AND ($3::date IS NULL OR ((taken_at AT TIME ZONE 'UTC') + make_interval(secs => coalesce(tz_offset_s,0)))::date >= $3)
           AND ($4::date IS NULL OR ((taken_at AT TIME ZONE 'UTC') + make_interval(secs => coalesce(tz_offset_s,0)))::date <= $4)
           AND ($5::text[] IS NULL OR assets.id=ANY($5))
         ORDER BY array_position($5,assets.id), assets.taken_at DESC NULLS LAST, assets.id
         LIMIT $6 OFFSET $7");
    let rows = c
        .query(
            &sql,
            &[
                &pid,
                &q.media_type,
                &q.from_date,
                &q.to_date,
                &ranked,
                &(limit as i64 + 1),
                &q.offset,
            ],
        )
        .await?;
    drop(c);
    let next_offset = (rows.len() > limit).then(|| q.offset + limit as i64);
    let ordered: Vec<_> = rows
        .into_iter()
        .take(limit)
        .map(|row| {
            let id: String = row.get(0);
            let score = scores.get(id.as_str()).copied().flatten();
            (id, score)
        })
        .collect();
    let mut items = hydrate_media_items(&app, &ordered, true).await?;
    let transcript_snippets = raw["transcript_snippets"].as_object();
    let caption_snippets = raw["caption_snippets"].as_object();

    if let Some(map) = transcript_snippets {
        for item in &mut items {
            if let Some(s) = map.get(&item.id).and_then(|v| v.as_str()) {
                item.transcript_snippet = Some(s.to_string());
            }
        }
    }
    if let Some(map) = caption_snippets {
        for item in &mut items {
            if let Some(s) = map.get(&item.id).and_then(|v| v.as_str()) {
                item.caption_snippet = Some(s.to_string());
            }
        }
    }
    Ok(Json(MediaPage {
        query: term,
        semantic,
        total: items.len(),
        items: items
            .into_iter()
            .map(|item| PageItem {
                taken_at: item.taken_at,
                item,
            })
            .collect(),
        next_offset,
    }))
}

/// `GET /v1/media/similar/{id}` — finds visually & semantically similar photos/videos
/// using exact cosine similarity on the in-memory `wemm2b` 2048-d embedding matrix.
pub async fn similar_media(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<SimilarQuery>,
) -> ApiResult<Json<MediaSearchResponse>> {
    if !util::is_content_id(&id) {
        return Err(ApiError::NotFound);
    }
    let limit = q.limit.unwrap_or(24).clamp(1, 200);
    let hits = app.ml.vectors.similar(&app.pool, &id, limit + 32).await?;
    let ordered: Vec<(String, Option<f32>)> = hits
        .into_iter()
        .map(|h| (h.id, Some(h.similarity)))
        .collect();
    let mut items = hydrate_media_items(&app, &ordered, true).await?;
    items.truncate(limit);
    let total = items.len();
    Ok(Json(MediaSearchResponse {
        query: format!("similar:{id}"),
        semantic: "ready".into(),
        total,
        items,
    }))
}

/// `GET /v1/media/assets/{id}` — single structured `MediaSearchItem` lookup.
pub async fn get_media_item(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<MediaSearchItem>> {
    if !util::is_content_id(&id) {
        return Err(ApiError::NotFound);
    }
    let mut items = hydrate_media_items(&app, &[(id, None)], false).await?;
    let item = items.pop().ok_or(ApiError::NotFound)?;
    Ok(Json(item))
}
