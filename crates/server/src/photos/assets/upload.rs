//! Adding to the library: which content it already has, and the upload
//! itself.

use std::collections::HashMap;
use std::path::Path;

use atlas_core::queue;
use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::sync::Semaphore;

use crate::upload::{Received, check_claimed_hash, header_time, receive};
use crate::{ApiResult, App, AppState, util};

#[derive(Deserialize)]
pub struct Hashes {
    hashes: Vec<String>,
    #[serde(default)]
    verify_originals: bool,
}

/// The default checks the catalog for upload deduplication. Before freeing
/// device space, opt into hashing the bytes of each requested live original.
pub async fn exists(State(app): State<AppState>, Json(b): Json<Hashes>) -> ApiResult<Json<Value>> {
    if b.verify_originals {
        if b.hashes.len() > 200 {
            return Err(crate::ApiError::BadRequest(
                "at most 200 originals per verification",
            ));
        }
        let have = verified_originals(&app, &b.hashes).await?;
        // Clients require this explicit marker: old servers ignore the new
        // request field and only answer with catalog membership.
        return Ok(Json(json!({ "have": have, "verified_originals": true })));
    }
    if b.hashes.len() > 10_000 {
        return Err(crate::ApiError::BadRequest(
            "at most 10000 hashes per request",
        ));
    }
    let c = app.pool.get().await?;
    let have: Vec<String> = c
        .query("SELECT id FROM assets WHERE id = ANY($1)", &[&b.hashes])
        .await?
        .iter()
        .map(|r| r.get(0))
        .collect();
    Ok(Json(json!({ "have": have })))
}

// Keep cleanup I/O bounded across callers, even for long videos. Each
// request hashes one file at a time without occupying a database client.
static VERIFY_READERS: Semaphore = Semaphore::const_new(2);

async fn verified_originals(app: &App, ids: &[String]) -> ApiResult<Vec<String>> {
    const LIVE: &str = "SELECT id, orig_path FROM assets WHERE id = ANY($1) AND trashed_at IS NULL";
    let rows = app.pool.get().await?.query(LIVE, &[&ids]).await?;
    let mut verified = HashMap::new();
    let mut buffer = vec![0; 256 * 1024];
    for row in rows {
        let id: String = row.get(0);
        let path: String = row.get(1);
        let Ok(_permit) = VERIFY_READERS.acquire().await else {
            break;
        };
        if let Some(version) =
            verify_original(&app.cfg.photos_dir, Path::new(&path), &id, &mut buffer).await
        {
            verified.insert(id, (path, version));
        }
    }
    if verified.is_empty() {
        return Ok(vec![]);
    }

    // Large batches take time. Exclude anything moved, trashed, rewritten
    // or deleted since its check at the start of this request.
    let rows = app.pool.get().await?.query(LIVE, &[&ids]).await?;
    let mut have = Vec::new();
    for row in rows {
        let id: &str = row.get(0);
        if let Some((path, version)) = verified.get(id)
            && row.get::<_, &str>(1) == path
            && let Ok(current) = tokio::fs::metadata(path).await
            && current.is_file()
            && current.len() == version.len()
            && current
                .modified()
                .is_ok_and(|m| Some(m) == version.modified().ok())
        {
            have.push(id.to_string());
        }
    }
    Ok(have)
}

async fn verify_original(
    root: &Path,
    path: &Path,
    id: &str,
    buffer: &mut [u8],
) -> Option<std::fs::Metadata> {
    let path = util::confine(root, path).await?;
    if !tokio::fs::metadata(&path).await.ok()?.is_file() {
        return None;
    }
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let version = file.metadata().await.ok()?;
    let mut remaining = version.len();
    let mut hasher = Sha256::new();
    loop {
        let bytes = file.read(buffer).await.ok()?;
        if bytes == 0 {
            break;
        }
        remaining = remaining.checked_sub(bytes as u64)?;
        hasher.update(&buffer[..bytes]);
    }
    (remaining == 0 && util::hex(&hasher.finalize()) == id).then_some(version)
}

/// PUT /v1/assets — the raw file as the body.
///
///   X-Filename       original name (percent-encoded UTF-8)
///   X-Taken-At       capture time, unix seconds (optional)
///   X-Content-Hash   SHA-256 the client computed (optional, verified)
///   X-Source         where it comes from (default "iphone")
///
/// The asset id is the SHA-256 of the received bytes, so the same content
/// collapses to one asset whichever path it arrives by. Stored at
/// originals/YYYY/MM/<id>.<ext>; the thumbnail, metadata, embedding and face
/// jobs are queued, the first two ahead of any backlog.
pub async fn upload(
    State(app): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    let received = receive(body, &app.cfg.incoming_dir(), app.cfg.max_upload).await?;
    let id = received.hash.clone();
    let outcome = store_upload(&app, &headers, &received).await;
    if !matches!(outcome, Ok(true)) {
        let _ = tokio::fs::remove_file(&received.path).await;
    }
    let created = outcome?;
    Ok(Json(json!({ "id": id, "exists": !created })).into_response())
}

/// Returns whether a new asset was created (the temp file was then moved).
async fn store_upload(app: &App, headers: &HeaderMap, received: &Received) -> ApiResult<bool> {
    check_claimed_hash(headers, &received.hash)?;
    let id = &received.hash;
    let c = app.pool.get().await?;
    if c.query_opt("SELECT 1 FROM assets WHERE id = $1", &[id])
        .await?
        .is_some()
    {
        return Ok(false);
    }
    let name = util::client_filename(headers.get("x-filename").and_then(|v| v.to_str().ok()));
    let ext = util::media_ext(&name);
    let taken = header_time(headers, "x-taken-at");
    let source = headers
        .get("x-source")
        .and_then(|v| v.to_str().ok())
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 32
                && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
        .unwrap_or("iphone");

    let month = taken
        .map(|t| t.format("%Y/%m").to_string())
        .unwrap_or_else(|| "0000/00".into());
    let dir = app.cfg.originals_dir().join(month);
    tokio::fs::create_dir_all(&dir).await?;
    let dest = dir.join(format!("{id}.{ext}"));
    tokio::fs::rename(&received.path, &dest).await?;

    let kind = if util::is_video_ext(ext) {
        "video"
    } else {
        "photo"
    };
    let inserted = c
        .execute(
            "INSERT INTO assets (id, type, taken_at, taken_src, orig_path, orig_name, size_bytes, source)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT (id) DO NOTHING",
            &[
                id,
                &kind,
                &taken,
                &taken.map(|_| "upload"),
                &dest.to_string_lossy().as_ref(),
                &name,
                &(received.size as i64),
                &source,
            ],
        )
        .await?;
    // embeddings and faces read the thumbnail: the thumbnail job queues them
    queue::enqueue(&c, queue::THUMB, "asset", id, queue::PRIORITY_INTERACTIVE).await?;
    queue::enqueue(
        &c,
        queue::META,
        "asset",
        id,
        queue::PRIORITY_INTERACTIVE + 10,
    )
    .await?;
    app.jobs_wake.notify_waiters();
    drop(c);
    if inserted > 0 {
        crate::storage::bridge::sync_asset_to_media_bucket(
            app,
            id,
            ext,
            &name,
            received.size as i64,
            taken,
        )
        .await?;
        app.webhooks.emit_photos(
            "photo.uploaded",
            json!({
                "asset_id": id,
                "media_type": kind,
                "filename": name,
                "size_bytes": received.size as i64,
            }),
        );
    }
    Ok(inserted > 0)
}
