//! Bidirectional synchronization between the unified `objects` catalog and the
//! domain-specific `assets` (`media` bucket) and `drive_folders`/`drive_files`
//! (`files` bucket) tables.

use std::path::Path;

use atlas_core::queue;
use chrono::{DateTime, Utc};
use tokio_postgres::Transaction;

use crate::drive::mime_for;
use crate::{ApiError, ApiResult, App, util};

/// Ensures every folder component of `key` (`a/b/c.pdf` -> folders `a`, `b`) exists
/// in `drive_folders`, and upserts the corresponding `drive_files` row, returning its `id`.
pub(super) async fn sync_files_object_to_drive(
    c: &Transaction<'_>,
    key: &str,
    sha256: &str,
    size_bytes: i64,
    content_type: &str,
    modified_at: DateTime<Utc>,
) -> ApiResult<Option<i64>> {
    if key.ends_with('/') {
        return Ok(None);
    }
    let segments: Vec<&str> = key.split('/').filter(|s| !s.is_empty()).collect();
    let Some((&file_name, folder_segs)) = segments.split_last() else {
        return Ok(None);
    };

    let mut parent_id: Option<i64> = None;
    for seg in folder_segs {
        let row = c
            .query_one(
                "INSERT INTO drive_folders (parent_id, name)
                 VALUES ($1, $2)
                 ON CONFLICT (parent_id, name) DO UPDATE SET name = EXCLUDED.name
                 RETURNING id",
                &[&parent_id, &seg],
            )
            .await?;
        parent_id = Some(row.get(0));
    }

    let mime = if content_type == "application/octet-stream" {
        mime_for(file_name)
    } else {
        content_type
    };

    let existing = c
        .query_opt(
            "SELECT id FROM drive_files
              WHERE (folder_id = $1 OR ($1 IS NULL AND folder_id IS NULL)) AND name = $2 AND trashed_at IS NULL",
            &[&parent_id, &file_name],
        )
        .await?;

    let id: i64 = match existing {
        Some(r) => {
            let id: i64 = r.get(0);
            c.execute(
                "UPDATE drive_files
                    SET hash = $2, size_bytes = $3, mime = $4, modified_at = $5, source = 's3', text = NULL
                  WHERE id = $1",
                &[&id, &sha256, &size_bytes, &mime, &modified_at],
            )
            .await?;
            id
        }
        None => {
            c.query_one(
                "INSERT INTO drive_files (folder_id, name, hash, size_bytes, mime, modified_at, source)
                 VALUES ($1, $2, $3, $4, $5, $6, 's3')
                 RETURNING id",
                &[&parent_id, &file_name, &sha256, &size_bytes, &mime, &modified_at],
            )
            .await?
            .get(0)
        }
    };

    queue::requeue(
        c.client(),
        queue::DRIVE_TEXT,
        "drive_file",
        &id.to_string(),
        queue::PRIORITY_INTERACTIVE,
    )
    .await?;
    Ok(Some(id))
}

/// Mirror one Drive mutation in its own transaction. Resolve shared ancestors
/// once, then delete stale keys and upsert the new catalog rows in bulk.
pub(crate) async fn resync_drive_ids(tx: &Transaction<'_>, file_ids: &[i64]) -> ApiResult<()> {
    if file_ids.is_empty() {
        return Ok(());
    }

    // Use UNION over IDs instead of chasing a path per file. This terminates
    // even on a malformed cycle. Only paths rooted at a real root are usable.
    let rows = tx.query(
        "WITH RECURSIVE wanted AS (
             SELECT id, folder_id, name, trashed_at IS NOT NULL AS trashed
               FROM drive_files WHERE id = ANY($1) ORDER BY id FOR UPDATE
         ), ancestors AS (
             SELECT id, parent_id, name FROM drive_folders
              WHERE id IN (SELECT folder_id FROM wanted)
           UNION
             SELECT f.id, f.parent_id, f.name
               FROM drive_folders f JOIN ancestors a ON f.id = a.parent_id
         ), folders AS (
             SELECT id, parent_id,
                    coalesce(nullif(replace(trim(both '/' FROM name), '/', '-'), '') || '/', '') AS part
               FROM ancestors
         ), paths AS (
             SELECT id, part AS prefix FROM folders WHERE parent_id IS NULL
           UNION ALL
             SELECT f.id, p.prefix || f.part FROM folders f JOIN paths p ON f.parent_id = p.id
         )
         SELECT w.id, w.name, w.trashed, CASE WHEN w.folder_id IS NULL THEN '' ELSE p.prefix END
           FROM unnest($1::bigint[]) WITH ORDINALITY AS req(id, ord)
           JOIN wanted w ON w.id = req.id LEFT JOIN paths p ON p.id = w.folder_id
          ORDER BY req.ord",
        &[&file_ids],
    ).await?;
    if rows.is_empty() {
        return Ok(());
    }
    let mut ids = Vec::with_capacity(rows.len());
    let mut keys = Vec::with_capacity(rows.len());
    let mut mimes = Vec::with_capacity(rows.len());
    for r in rows {
        let id: i64 = r.get(0);
        let name: &str = r.get(1);
        let mut key = r
            .get::<_, Option<String>>(3)
            .ok_or(ApiError::Conflict("invalid Drive folder ancestry"))?;
        key.push_str(&name.trim_matches('/').replace('/', "-"));
        if r.get(2) {
            key.push_str(&format!(".trashed-{id}"));
        }
        ids.push(id);
        keys.push(key);
        mimes.push(mime_for(name));
    }

    tx.execute(
        "DELETE FROM objects o USING unnest($1::bigint[], $2::text[]) AS moved(id, key)
          WHERE o.bucket = 'files' AND o.drive_file_id = moved.id AND o.key <> moved.key",
        &[&ids, &keys],
    )
    .await?;

    // Drive can have duplicate names, and distinct names can normalize to
    // one key. Preserve the previous last-requested-file-wins rule and
    // never update the same conflict target twice in one INSERT.
    tx.execute(
        r#"INSERT INTO objects (bucket, key, sha256, etag, size_bytes, content_type,
                                 drive_file_id, trashed_at, updated_at)
           SELECT DISTINCT ON (k.key) 'files', k.key, f.hash, '"' || left(f.hash, 32) || '"',
                  f.size_bytes, coalesce(f.mime, k.mime), f.id, f.trashed_at, coalesce(f.modified_at, now())
             FROM unnest($1::bigint[], $2::text[], $3::text[])
                  WITH ORDINALITY AS k(id, key, mime, ord)
             JOIN drive_files f ON f.id = k.id
            ORDER BY k.key, k.ord DESC
           ON CONFLICT (bucket, key) DO UPDATE
             SET sha256 = EXCLUDED.sha256,
                 etag = EXCLUDED.etag,
                 size_bytes = EXCLUDED.size_bytes,
                 content_type = EXCLUDED.content_type,
                 drive_file_id = EXCLUDED.drive_file_id,
                 trashed_at = EXCLUDED.trashed_at,
                 updated_at = EXCLUDED.updated_at"#,
        &[&ids, &keys, &mimes],
    ).await?;
    Ok(())
}

/// Ingests a photo or video uploaded to the `media` bucket into `assets` and queues
/// thumbnail + EXIF/embedding/vision jobs, returning `Some(asset_id)` if it is a media file.
/// Leaves `source_blob_or_temp` intact if another row needs it, or copies/moves into `originals/`.
pub async fn ingest_media_bucket_object(
    app: &App,
    key: &str,
    sha256: &str,
    size_bytes: u64,
    source_file: &Path,
    taken_at: Option<DateTime<Utc>>,
) -> ApiResult<Option<String>> {
    let file_name = key.rsplit('/').next().unwrap_or(key);
    let ext = util::media_ext(file_name);
    if ext == "bin" {
        // Non-photo/video object placed in media bucket stays as a standard blob object
        return Ok(None);
    }

    let c = app.pool.get().await?;
    if c.query_opt("SELECT 1 FROM assets WHERE id = $1", &[&sha256])
        .await?
        .is_some()
    {
        return Ok(Some(sha256.to_string()));
    }

    let month = taken_at
        .map(|t| t.format("%Y/%m").to_string())
        .unwrap_or_else(|| "0000/00".into());
    let dir = app.cfg.originals_dir().join(month);
    tokio::fs::create_dir_all(&dir).await?;
    let dest = dir.join(format!("{sha256}.{ext}"));
    if !tokio::fs::try_exists(&dest).await.unwrap_or(false) {
        // Copy if source is already in blobs_dir or hardlink/copy atomically
        if tokio::fs::hard_link(source_file, &dest).await.is_err() {
            let tmp = dir.join(util::temp_name("asset"));
            tokio::fs::copy(source_file, &tmp).await?;
            tokio::fs::rename(&tmp, &dest).await?;
        }
    }

    let kind = if util::is_video_ext(ext) {
        "video"
    } else {
        "photo"
    };
    c.execute(
        "INSERT INTO assets (id, type, taken_at, taken_src, orig_path, orig_name, size_bytes, source)
         VALUES ($1, $2, $3, $4, $5, $6, $7, 's3')
         ON CONFLICT (id) DO NOTHING",
        &[
            &sha256,
            &kind,
            &taken_at,
            &taken_at.map(|_| "upload"),
            &dest.to_string_lossy().as_ref(),
            &file_name,
            &(size_bytes as i64),
        ],
    )
    .await?;

    queue::enqueue(
        &c,
        queue::THUMB,
        "asset",
        sha256,
        queue::PRIORITY_INTERACTIVE,
    )
    .await?;
    queue::enqueue(
        &c,
        queue::META,
        "asset",
        sha256,
        queue::PRIORITY_INTERACTIVE + 10,
    )
    .await?;
    drop(c);
    app.jobs_wake.notify_waiters();
    Ok(Some(sha256.to_string()))
}

/// Projects an asset uploaded via `PUT /v1/assets` into `objects` (`bucket = 'media'`).
pub async fn sync_asset_to_media_bucket(
    app: &App,
    asset_id: &str,
    ext: &str,
    orig_name: &str,
    size_bytes: i64,
    taken_at: Option<DateTime<Utc>>,
) -> ApiResult<()> {
    let month = taken_at
        .map(|t| t.format("%Y/%m").to_string())
        .unwrap_or_else(|| "0000/00".into());
    let key = format!("{month}/{asset_id}.{ext}");
    let etag = format!("\"{}\"", &asset_id[..asset_id.len().min(32)]);
    let content_type = mime_for(&format!("x.{ext}"));
    let meta = serde_json::json!({ "original-name": orig_name });

    let c = app.pool.get().await?;
    c.execute(
        "INSERT INTO objects (bucket, key, sha256, etag, size_bytes, content_type, custom_metadata, asset_id)
         VALUES ('media', $1, $2, $3, $4, $5, $6, $2)
         ON CONFLICT (bucket, key) DO NOTHING",
        &[&key, &asset_id, &etag, &size_bytes, &content_type, &meta],
    )
    .await?;
    Ok(())
}
