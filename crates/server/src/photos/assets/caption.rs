//! Local VLM scene & document captions: `GET /v1/assets/{id}/caption` and
//! `PUT /v1/assets/{id}/caption`.

use atlas_common::models::{AssetCaption, PutCaptionRequest};
use axum::Json;
use axum::extract::{Path, State};
use tokio_postgres::Row;

use crate::{ApiError, ApiResult, AppState, util};

pub(crate) fn validate_put_request(req: &PutCaptionRequest) -> ApiResult<()> {
    if req.caption.trim().is_empty() {
        return Err(ApiError::BadRequest("caption must not be empty"));
    }
    if req.model.trim().is_empty() {
        return Err(ApiError::BadRequest("model must not be empty"));
    }
    if !req.entities.is_object() {
        return Err(ApiError::BadRequest("entities must be a JSON object"));
    }
    Ok(())
}

pub(crate) fn normalize_tags(tags: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(tags.len());
    for tag in tags {
        let trimmed = tag.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing: &String| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn caption_from_row(row: &Row) -> AssetCaption {
    AssetCaption {
        asset_id: row.get(0),
        caption: row.get(1),
        scene_type: row.get(2),
        tags: row.get(3),
        entities: row.get(4),
        model: row.get(5),
        created_at: row.get(6),
        updated_at: row.get(7),
    }
}

/// `GET /v1/assets/{id}/caption` — returns the stored VLM caption, scene type,
/// tags, and extracted entities for an asset, or 404 when none exists.
pub async fn get_caption(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<AssetCaption>> {
    if !util::is_content_id(&id) {
        return Err(ApiError::NotFound);
    }
    let c = app.pool.get().await?;
    let row = c
        .query_opt(
            "SELECT asset_id, caption, scene_type, tags, entities, model, created_at, updated_at
             FROM asset_captions
             WHERE asset_id = $1",
            &[&id],
        )
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(Json(caption_from_row(&row)))
}

/// `PUT /v1/assets/{id}/caption` — upserts the VLM caption, scene type, tags,
/// structured entities, and model name for an asset.
pub async fn put_caption(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<PutCaptionRequest>,
) -> ApiResult<Json<AssetCaption>> {
    if !util::is_content_id(&id) {
        return Err(ApiError::NotFound);
    }
    validate_put_request(&req)?;

    let caption = req.caption.trim();
    let scene_type = req.scene_type.trim();
    let tags = normalize_tags(&req.tags);
    let model = req.model.trim();

    let c = app.pool.get().await?;
    let exists = c
        .query_opt("SELECT 1 FROM assets WHERE id = $1", &[&id])
        .await?
        .is_some();
    if !exists {
        return Err(ApiError::NotFound);
    }

    let row = c
        .query_one(
            "INSERT INTO asset_captions (asset_id, caption, scene_type, tags, entities, model)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (asset_id) DO UPDATE
                 SET caption    = EXCLUDED.caption,
                     scene_type = EXCLUDED.scene_type,
                     tags       = EXCLUDED.tags,
                     entities   = EXCLUDED.entities,
                     model      = EXCLUDED.model,
                     updated_at = now()
             RETURNING asset_id, caption, scene_type, tags, entities, model, created_at, updated_at",
            &[&id, &caption, &scene_type, &tags, &req.entities, &model],
        )
        .await?;

    Ok(Json(caption_from_row(&row)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn valid_request() -> PutCaptionRequest {
        PutCaptionRequest {
            caption: "A sunlit alpine lake surrounded by pine trees and snow-capped peaks.".into(),
            scene_type: "landscape".into(),
            tags: vec!["lake".into(), "mountains".into(), "alpine".into()],
            entities: json!({"objects": ["lake", "pine trees"], "weather": "sunny"}),
            model: "qwen2.5-vl-7b".into(),
        }
    }

    #[test]
    fn validates_put_request_fields() {
        assert!(validate_put_request(&valid_request()).is_ok());

        let mut empty_caption = valid_request();
        empty_caption.caption = "   ".into();
        assert!(matches!(
            validate_put_request(&empty_caption),
            Err(ApiError::BadRequest(_))
        ));

        let mut empty_model = valid_request();
        empty_model.model = " ".into();
        assert!(matches!(
            validate_put_request(&empty_model),
            Err(ApiError::BadRequest(_))
        ));

        let mut non_object_entities = valid_request();
        non_object_entities.entities = json!(["not", "an", "object"]);
        assert!(matches!(
            validate_put_request(&non_object_entities),
            Err(ApiError::BadRequest(_))
        ));
    }

    #[test]
    fn normalizes_and_deduplicates_tags() {
        let tags = vec![
            " receipt ".into(),
            "".into(),
            "   ".into(),
            "invoice".into(),
            "receipt".into(),
            "tax".into(),
        ];
        assert_eq!(normalize_tags(&tags), vec!["receipt", "invoice", "tax"]);
    }

    #[test]
    fn put_request_defaults_optional_fields() {
        let json = r#"{"caption": "A printed train ticket.", "model": "qwen2.5-vl-7b"}"#;
        let req: PutCaptionRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.caption, "A printed train ticket.");
        assert_eq!(req.scene_type, "");
        assert!(req.tags.is_empty());
        assert_eq!(req.entities, json!({}));
        assert_eq!(req.model, "qwen2.5-vl-7b");
    }
}
