//! Video speech transcripts: `GET /v1/assets/{id}/transcript` and
//! `PUT /v1/assets/{id}/transcript`.

use atlas_common::models::{AssetTranscript, PutTranscriptRequest, TranscriptSegment};
use axum::Json;
use axum::extract::{Path, State};
use serde_json::Value;
use tokio_postgres::Row;

use crate::{ApiError, ApiResult, AppState, util};

const MAX_TRANSCRIPT_TEXT_BYTES: usize = 1_000_000;
const MAX_TRANSCRIPT_SEGMENTS: usize = 20_000;
const MAX_SEGMENT_TEXT_BYTES: usize = 16_384;
const MAX_LANGUAGE_LEN: usize = 32;
const MAX_MODEL_LEN: usize = 128;

pub(crate) fn validate_put_request(req: &PutTranscriptRequest) -> ApiResult<()> {
    let model = req.model.trim();
    if model.is_empty() || model.chars().count() > MAX_MODEL_LEN {
        return Err(ApiError::BadRequest("model must be 1 to 128 characters"));
    }
    if req.language.trim().chars().count() > MAX_LANGUAGE_LEN {
        return Err(ApiError::BadRequest(
            "language must be at most 32 characters",
        ));
    }
    if req.text.len() > MAX_TRANSCRIPT_TEXT_BYTES {
        return Err(ApiError::BadRequest("transcript text exceeds 1 MB limit"));
    }
    if req.segments.len() > MAX_TRANSCRIPT_SEGMENTS {
        return Err(ApiError::BadRequest("too many transcript segments"));
    }
    if let Some(d) = req.duration_s
        && (!d.is_finite() || d < 0.0)
    {
        return Err(ApiError::BadRequest(
            "duration_s must be a non-negative finite number",
        ));
    }
    for seg in &req.segments {
        if !seg.start_s.is_finite()
            || !seg.end_s.is_finite()
            || seg.start_s < 0.0
            || seg.end_s < seg.start_s
        {
            return Err(ApiError::BadRequest(
                "segment timestamps must be non-negative and end_s >= start_s",
            ));
        }
        if seg.text.len() > MAX_SEGMENT_TEXT_BYTES {
            return Err(ApiError::BadRequest("segment text exceeds 16 KB limit"));
        }
    }
    Ok(())
}

fn transcript_from_row(row: &Row) -> AssetTranscript {
    let raw_segments: Value = row.get(3);
    let segments: Vec<TranscriptSegment> = serde_json::from_value(raw_segments).unwrap_or_default();
    AssetTranscript {
        asset_id: row.get(0),
        language: row.get(1),
        text: row.get(2),
        segments,
        model: row.get(4),
        duration_s: row.get(5),
        created_at: row.get(6),
        updated_at: row.get(7),
    }
}

/// `GET /v1/assets/{id}/transcript` — returns the stored transcript and
/// timestamped segments for an asset, or 404 when none exists.
pub async fn get_transcript(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<AssetTranscript>> {
    if !util::is_content_id(&id) {
        return Err(ApiError::NotFound);
    }
    let c = app.pool.get().await?;
    let row = c
        .query_opt(
            "SELECT asset_id, language, text, segments, model, duration_s, created_at, updated_at
             FROM asset_transcripts
             WHERE asset_id = $1",
            &[&id],
        )
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(Json(transcript_from_row(&row)))
}

/// `PUT /v1/assets/{id}/transcript` — upserts the transcript, language,
/// timestamped segments, model name, and optional duration for an asset.
pub async fn put_transcript(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<PutTranscriptRequest>,
) -> ApiResult<Json<AssetTranscript>> {
    if !util::is_content_id(&id) {
        return Err(ApiError::NotFound);
    }
    validate_put_request(&req)?;

    let segments_json = serde_json::to_value(&req.segments)?;
    let language = req.language.trim();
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
            "INSERT INTO asset_transcripts (asset_id, language, text, segments, model, duration_s)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (asset_id) DO UPDATE
                 SET language   = EXCLUDED.language,
                     text       = EXCLUDED.text,
                     segments   = EXCLUDED.segments,
                     model      = EXCLUDED.model,
                     duration_s = EXCLUDED.duration_s,
                     updated_at = now()
             RETURNING asset_id, language, text, segments, model, duration_s, created_at, updated_at",
            &[&id, &language, &req.text, &segments_json, &model, &req.duration_s],
        )
        .await?;

    Ok(Json(transcript_from_row(&row)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_request() -> PutTranscriptRequest {
        PutTranscriptRequest {
            language: "de".into(),
            text: "Guten Morgen zusammen".into(),
            segments: vec![TranscriptSegment {
                start_s: 0.0,
                end_s: 2.4,
                text: "Guten Morgen zusammen".into(),
            }],
            model: "whisper-large-v3-turbo".into(),
            duration_s: Some(12.5),
        }
    }

    #[test]
    fn validates_put_request_fields() {
        assert!(validate_put_request(&valid_request()).is_ok());

        let mut empty_model = valid_request();
        empty_model.model = "   ".into();
        assert!(matches!(
            validate_put_request(&empty_model),
            Err(ApiError::BadRequest(_))
        ));

        let mut negative_duration = valid_request();
        negative_duration.duration_s = Some(-1.0);
        assert!(matches!(
            validate_put_request(&negative_duration),
            Err(ApiError::BadRequest(_))
        ));

        let mut inverted_segment = valid_request();
        inverted_segment.segments[0].start_s = 5.0;
        inverted_segment.segments[0].end_s = 4.0;
        assert!(matches!(
            validate_put_request(&inverted_segment),
            Err(ApiError::BadRequest(_))
        ));

        let mut negative_start = valid_request();
        negative_start.segments[0].start_s = -0.5;
        assert!(matches!(
            validate_put_request(&negative_start),
            Err(ApiError::BadRequest(_))
        ));
    }

    #[test]
    fn segment_deserializes_whisper_start_end_aliases() {
        let json = r#"{"start": 1.25, "end": 3.5, "text": "hello world"}"#;
        let seg: TranscriptSegment = serde_json::from_str(json).unwrap();
        assert_eq!(seg.start_s, 1.25);
        assert_eq!(seg.end_s, 3.5);
        assert_eq!(seg.text, "hello world");
    }
}
