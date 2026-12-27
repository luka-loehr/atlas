//! Core object operations: streaming upload (`put`), zero-copy Range-capable
//! download (`get`/`head`), `stat`, `list` (S3 ListObjectsV2 semantics + search),
//! server-side `copy`, single & batch `delete`, and unreferenced blob GC.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use atlas_common::crypto::{ct_eq, hex_encode, hmac_sha256};
use atlas_common::models::{ListObjectsResponse, ObjectInfo, PutObjectResponse};
use atlas_common::s3::{
    ChunkSigContext, EMPTY_SHA256, STREAMING_SHA256_PAYLOAD, STREAMING_UNSIGNED_PAYLOAD_TRAILER,
    derive_signing_key, parse_authorization_header,
};
use atlas_common::validate::normalize_object_key;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use futures_util::StreamExt;
use md5::Md5;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio_postgres::Row;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use super::bridge::{ingest_media_bucket_object, sync_files_object_to_drive};
use super::buckets::{enforce_quotas, require_bucket};
use crate::drive::mime_for;
use crate::iam::Principal;
use crate::{ApiError, ApiResult, App, util};

pub const OBJECT_COLS: &str = "o.bucket, o.key, o.size_bytes, o.etag, o.sha256, o.content_type, o.custom_metadata, o.asset_id, o.drive_file_id, o.created_at, o.updated_at";

pub fn object_from_row(r: &Row) -> ObjectInfo {
    let meta_val: Value = r.get(6);
    let mut metadata = BTreeMap::new();
    if let Some(obj) = meta_val.as_object() {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                metadata.insert(k.clone(), s.to_string());
            } else {
                metadata.insert(k.clone(), v.to_string());
            }
        }
    }
    ObjectInfo {
        bucket: r.get(0),
        key: r.get(1),
        size: r.get(2),
        etag: r.get(3),
        sha256: r.get(4),
        content_type: r.get(5),
        metadata,
        asset_id: r.get(7),
        drive_file_id: r.get(8),
        snippet: None,
        created_at: r.get(9),
        updated_at: r.get(10),
    }
}

/// Extracts `x-amz-meta-*` headers into a clean lowercase key/value map (max 32 entries, 4 KB total).
pub fn extract_custom_metadata(headers: &HeaderMap) -> ApiResult<BTreeMap<String, String>> {
    let mut meta = BTreeMap::new();
    let mut total = 0usize;
    for (name, val) in headers {
        if let Some(suffix) = name.as_str().strip_prefix("x-amz-meta-") {
            let clean_key = suffix.trim().to_ascii_lowercase();
            if clean_key.is_empty() || meta.len() >= 32 {
                continue;
            }
            let val_str = val
                .to_str()
                .map_err(|_| ApiError::BadRequest("non-ASCII x-amz-meta header"))?
                .trim();
            total += clean_key.len() + val_str.len();
            if total > 4096 {
                return Err(ApiError::BadRequest("custom metadata exceeds 4 KB limit"));
            }
            meta.insert(clean_key, val_str.to_string());
        }
    }
    Ok(meta)
}

pub struct StreamedTemp {
    pub path: PathBuf,
    pub sha256: String,
    pub md5: String,
    pub size: u64,
}

pub struct OwnedChunkSigContext {
    pub signing_key: [u8; 32],
    pub amz_date: String,
    pub scope_str: String,
    pub seed_signature: String,
}

impl OwnedChunkSigContext {
    pub fn as_ref(&self) -> ChunkSigContext<'_> {
        ChunkSigContext {
            signing_key: &self.signing_key,
            amz_date: &self.amz_date,
            scope_str: &self.scope_str,
            seed_signature: &self.seed_signature,
        }
    }
}

/// Resolves the SigV4 chunk signing context when `x-amz-content-sha256` is
/// `STREAMING-AWS4-HMAC-SHA256-PAYLOAD`. Returns `Ok(None)` for non-chunked or
/// unsigned streaming uploads.
pub async fn resolve_chunk_sig_context(
    app: &App,
    headers: &HeaderMap,
) -> ApiResult<Option<OwnedChunkSigContext>> {
    let is_signed_streaming = headers
        .get("x-amz-content-sha256")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == STREAMING_SHA256_PAYLOAD);
    if !is_signed_streaming {
        return Ok(None);
    }

    let auth_val = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or(ApiError::Forbidden("SignatureDoesNotMatch"))?;
    let parsed = parse_authorization_header(auth_val)
        .map_err(|_| ApiError::Forbidden("SignatureDoesNotMatch"))?;
    let amz_date = headers
        .get("x-amz-date")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or(ApiError::Forbidden("SignatureDoesNotMatch"))?;

    let key = app
        .iam
        .cache
        .lookup(
            &app.pool,
            &app.cfg.token,
            app.cfg.default_key_rps,
            app.cfg.default_key_burst,
            &parsed.scope.access_key_id,
        )
        .await?
        .ok_or(ApiError::Forbidden("SignatureDoesNotMatch"))?;

    let signing_key = derive_signing_key(
        &key.secret_plain,
        &parsed.scope.date,
        &parsed.scope.region,
        &parsed.scope.service,
    );
    let scope_str = format!(
        "{}/{}/{}/aws4_request",
        parsed.scope.date, parsed.scope.region, parsed.scope.service
    );
    Ok(Some(OwnedChunkSigContext {
        signing_key,
        amz_date,
        scope_str,
        seed_signature: parsed.signature,
    }))
}

const MAX_CHUNK_HEADER_LINE: usize = 8 * 1024;
const MAX_TRAILER_BYTES: usize = 64 * 1024;

fn parse_chunk_header_line(line: &[u8]) -> ApiResult<(u64, Option<String>)> {
    let line_str = std::str::from_utf8(line)
        .map_err(|_| ApiError::BadRequest("malformed aws-chunked body"))?;
    let mut parts = line_str.split(';');
    let size_hex = parts.next().unwrap_or("").trim();
    if size_hex.is_empty() || !size_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ApiError::BadRequest("malformed aws-chunked body"));
    }
    let chunk_size = u64::from_str_radix(size_hex, 16)
        .map_err(|_| ApiError::BadRequest("malformed aws-chunked body"))?;
    let mut claimed_sig: Option<String> = None;
    for ext in parts {
        if let Some(s) = ext.trim().strip_prefix("chunk-signature=") {
            claimed_sig = Some(s.trim().to_string());
        }
    }
    Ok((chunk_size, claimed_sig))
}

fn verify_chunk_signature(
    ctx: &ChunkSigContext<'_>,
    prev_sig: &str,
    claimed_sig: Option<&str>,
    chunk_sha256_hex: &str,
) -> ApiResult<String> {
    let claimed = claimed_sig
        .ok_or(ApiError::Forbidden("SignatureDoesNotMatch"))?
        .to_ascii_lowercase();
    let sts = format!(
        "AWS4-HMAC-SHA256-PAYLOAD\n{}\n{}\n{}\n{}\n{}",
        ctx.amz_date, ctx.scope_str, prev_sig, EMPTY_SHA256, chunk_sha256_hex
    );
    let expected = hex_encode(&hmac_sha256(ctx.signing_key, sts.as_bytes()));
    if !ct_eq(expected.as_bytes(), claimed.as_bytes()) {
        return Err(ApiError::Forbidden("SignatureDoesNotMatch"));
    }
    Ok(expected)
}

enum ChunkDecodeState {
    HeaderLine,
    Data {
        remaining: u64,
        claimed_sig: Option<String>,
        chunk_sha: Sha256,
    },
    DataCrlf {
        cr_seen: bool,
    },
    Trailers {
        total_trailer_bytes: usize,
    },
    Done,
}

async fn stream_aws_chunked_to_file(
    body: Body,
    file: &mut tokio::fs::File,
    max_bytes: u64,
    sig_ctx: Option<&ChunkSigContext<'_>>,
) -> ApiResult<(String, String, u64)> {
    let mut obj_sha = Sha256::new();
    let mut obj_md5 = Md5::new();
    let mut total_size = 0u64;
    let mut line_buf: Vec<u8> = Vec::with_capacity(128);
    let mut prev_sig = sig_ctx.map(|c| c.seed_signature.to_ascii_lowercase());
    let mut state = ChunkDecodeState::HeaderLine;
    let mut stream = body.into_data_stream();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| ApiError::BadRequest("upload stream interrupted"))?;
        let mut slice: &[u8] = &chunk;
        while !slice.is_empty() {
            match &mut state {
                ChunkDecodeState::HeaderLine => {
                    if let Some(nl_pos) = slice.iter().position(|&b| b == b'\n') {
                        let before_nl = &slice[..nl_pos];
                        if line_buf.len() + before_nl.len() > MAX_CHUNK_HEADER_LINE + 1 {
                            return Err(ApiError::BadRequest("malformed aws-chunked body"));
                        }
                        line_buf.extend_from_slice(before_nl);
                        slice = &slice[nl_pos + 1..];

                        if line_buf.pop() != Some(b'\r') {
                            return Err(ApiError::BadRequest("malformed aws-chunked body"));
                        }
                        let (chunk_size, claimed_sig) = parse_chunk_header_line(&line_buf)?;
                        line_buf.clear();

                        if chunk_size == 0 {
                            if let (Some(ctx), Some(prev)) = (sig_ctx, prev_sig.as_deref()) {
                                let next_sig = verify_chunk_signature(
                                    ctx,
                                    prev,
                                    claimed_sig.as_deref(),
                                    EMPTY_SHA256,
                                )?;
                                prev_sig = Some(next_sig);
                            }
                            state = ChunkDecodeState::Trailers {
                                total_trailer_bytes: 0,
                            };
                        } else {
                            if total_size
                                .checked_add(chunk_size)
                                .is_none_or(|s| s > max_bytes)
                            {
                                return Err(ApiError::TooLarge);
                            }
                            state = ChunkDecodeState::Data {
                                remaining: chunk_size,
                                claimed_sig,
                                chunk_sha: Sha256::new(),
                            };
                        }
                    } else {
                        if line_buf.len() + slice.len() > MAX_CHUNK_HEADER_LINE + 1 {
                            return Err(ApiError::BadRequest("malformed aws-chunked body"));
                        }
                        line_buf.extend_from_slice(slice);
                        slice = &[];
                    }
                }
                ChunkDecodeState::Data {
                    remaining,
                    claimed_sig,
                    chunk_sha,
                } => {
                    let take = (*remaining).min(slice.len() as u64) as usize;
                    let data = &slice[..take];
                    total_size += take as u64;
                    if total_size > max_bytes {
                        return Err(ApiError::TooLarge);
                    }
                    obj_sha.update(data);
                    obj_md5.update(data);
                    if sig_ctx.is_some() {
                        chunk_sha.update(data);
                    }
                    file.write_all(data).await?;
                    slice = &slice[take..];
                    *remaining -= take as u64;
                    if *remaining == 0 {
                        if let (Some(ctx), Some(prev)) = (sig_ctx, prev_sig.as_deref()) {
                            let chunk_hash = util::hex(&chunk_sha.finalize_reset());
                            let next_sig = verify_chunk_signature(
                                ctx,
                                prev,
                                claimed_sig.as_deref(),
                                &chunk_hash,
                            )?;
                            prev_sig = Some(next_sig);
                        }
                        state = ChunkDecodeState::DataCrlf { cr_seen: false };
                    }
                }
                ChunkDecodeState::DataCrlf { cr_seen } => {
                    if !*cr_seen {
                        if slice[0] != b'\r' {
                            return Err(ApiError::BadRequest("malformed aws-chunked body"));
                        }
                        *cr_seen = true;
                        slice = &slice[1..];
                    }
                    if !slice.is_empty() {
                        if slice[0] != b'\n' {
                            return Err(ApiError::BadRequest("malformed aws-chunked body"));
                        }
                        slice = &slice[1..];
                        state = ChunkDecodeState::HeaderLine;
                    }
                }
                ChunkDecodeState::Trailers {
                    total_trailer_bytes,
                } => {
                    if let Some(nl_pos) = slice.iter().position(|&b| b == b'\n') {
                        let before_nl = &slice[..nl_pos];
                        *total_trailer_bytes =
                            total_trailer_bytes.saturating_add(before_nl.len() + 1);
                        if *total_trailer_bytes > MAX_TRAILER_BYTES
                            || line_buf.len() + before_nl.len() > MAX_CHUNK_HEADER_LINE + 1
                        {
                            return Err(ApiError::BadRequest("malformed aws-chunked body"));
                        }
                        line_buf.extend_from_slice(before_nl);
                        slice = &slice[nl_pos + 1..];
                        if line_buf.pop() != Some(b'\r') {
                            return Err(ApiError::BadRequest("malformed aws-chunked body"));
                        }
                        let empty_line = line_buf.is_empty();
                        line_buf.clear();
                        if empty_line {
                            state = ChunkDecodeState::Done;
                        }
                    } else {
                        *total_trailer_bytes = total_trailer_bytes.saturating_add(slice.len());
                        if *total_trailer_bytes > MAX_TRAILER_BYTES
                            || line_buf.len() + slice.len() > MAX_CHUNK_HEADER_LINE + 1
                        {
                            return Err(ApiError::BadRequest("malformed aws-chunked body"));
                        }
                        line_buf.extend_from_slice(slice);
                        slice = &[];
                    }
                }
                ChunkDecodeState::Done => {
                    return Err(ApiError::BadRequest("malformed aws-chunked body"));
                }
            }
        }
    }

    match state {
        ChunkDecodeState::Done => {}
        ChunkDecodeState::Trailers { .. } if line_buf.is_empty() => {}
        _ => return Err(ApiError::BadRequest("malformed aws-chunked body")),
    }

    file.sync_all().await?;
    Ok((
        util::hex(&obj_sha.finalize()),
        util::hex(&obj_md5.finalize()),
        total_size,
    ))
}

/// Streams an HTTP request body to disk (decoding `aws-chunked` in constant memory if
/// `x-amz-content-sha256` uses `STREAMING-AWS4-HMAC-SHA256-PAYLOAD` or
/// `STREAMING-UNSIGNED-PAYLOAD-TRAILER`, verifying chained chunk signatures when signed),
/// computing both SHA-256 and MD5 incrementally.
pub async fn stream_body_to_temp(
    body: Body,
    headers: &HeaderMap,
    temp_dir: &Path,
    max_bytes: u64,
    sig_ctx: Option<&ChunkSigContext<'_>>,
) -> ApiResult<StreamedTemp> {
    let content_sha = headers
        .get("x-amz-content-sha256")
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    let is_signed_streaming = content_sha == Some(STREAMING_SHA256_PAYLOAD);
    let is_aws_chunked = is_signed_streaming
        || content_sha == Some(STREAMING_UNSIGNED_PAYLOAD_TRAILER)
        || headers
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("aws-chunked"));

    if is_signed_streaming && sig_ctx.is_none() {
        return Err(ApiError::Forbidden("SignatureDoesNotMatch"));
    }

    tokio::fs::create_dir_all(temp_dir).await?;
    let path = temp_dir.join(util::temp_name("s3put"));

    if is_aws_chunked {
        let mut file = tokio::fs::File::create(&path).await?;
        let res = stream_aws_chunked_to_file(body, &mut file, max_bytes, sig_ctx).await;
        match res {
            Ok((sha256, md5, size)) => {
                return Ok(StreamedTemp {
                    path,
                    sha256,
                    md5,
                    size,
                });
            }
            Err(e) => {
                drop(file);
                let _ = tokio::fs::remove_file(&path).await;
                return Err(e);
            }
        }
    }

    let mut file = tokio::fs::File::create(&path).await?;
    let mut sha = Sha256::new();
    let mut md5 = Md5::new();
    let mut size = 0u64;
    let mut stream = body.into_data_stream();

    let res: ApiResult<()> = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| ApiError::BadRequest("upload stream interrupted"))?;
            size += chunk.len() as u64;
            if size > max_bytes {
                return Err(ApiError::TooLarge);
            }
            sha.update(&chunk);
            md5.update(&chunk);
            file.write_all(&chunk).await?;
        }
        file.sync_all().await?;
        Ok(())
    }
    .await;

    if let Err(e) = res {
        drop(file);
        let _ = tokio::fs::remove_file(&path).await;
        return Err(e);
    }

    let sha_hex = util::hex(&sha.finalize());
    let md5_hex_str = util::hex(&md5.finalize());

    // Verify optional integrity headers if supplied by client
    if let Some(claimed_sha) = headers
        .get("x-amz-content-sha256")
        .or_else(|| headers.get("x-content-hash"))
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        && claimed_sha.len() == 64
        && claimed_sha != sha_hex
    {
        let _ = tokio::fs::remove_file(&path).await;
        return Err(ApiError::BadRequest("SHA-256 content digest mismatch"));
    }

    Ok(StreamedTemp {
        path,
        sha256: sha_hex,
        md5: md5_hex_str,
        size,
    })
}

/// Stores a completed temporary file (`temp_path`) as `(bucket, raw_key)`, handling
/// content-addressed blob deduplication, `media` asset ingestion, and `files` drive sync.
#[allow(clippy::too_many_arguments)]
pub async fn commit_object_from_temp(
    app: &App,
    principal: &Principal,
    bucket: &str,
    raw_key: &str,
    temp_path: &Path,
    sha256: &str,
    etag: &str,
    size: u64,
    content_type_override: Option<&str>,
    custom_metadata: BTreeMap<String, String>,
) -> ApiResult<PutObjectResponse> {
    let key = normalize_object_key(raw_key).ok_or(ApiError::BadRequest("invalid object key"))?;
    principal.require_bucket(bucket, "write")?;
    enforce_quotas(app, principal, bucket, size).await?;

    let content_type = content_type_override
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "binary/octet-stream")
        .map(str::to_string)
        .unwrap_or_else(|| mime_for(&key).to_string());

    // 1. If bucket == "media", ingest supported photos/videos into `assets`
    let asset_id = if bucket == "media" {
        ingest_media_bucket_object(app, &key, sha256, size, temp_path, None).await?
    } else {
        None
    };

    // 2. If not backed solely by `assets`, move into content-addressed `<blobs_dir>/<sha256>`
    if asset_id.is_none() {
        tokio::fs::create_dir_all(app.cfg.blobs_dir()).await?;
        let blob_dest = app.cfg.blobs_dir().join(sha256);
        if !tokio::fs::try_exists(&blob_dest).await.unwrap_or(false) {
            tokio::fs::rename(temp_path, &blob_dest).await?;
        }
    }
    let _ = tokio::fs::remove_file(temp_path).await;

    // 3. If bucket == "files", sync into `drive_folders` + `drive_files` + text extraction queue
    let now = Utc::now();
    let drive_file_id = if bucket == "files" {
        sync_files_object_to_drive(app, &key, sha256, size as i64, &content_type, now).await?
    } else {
        None
    };

    let meta_json =
        serde_json::to_value(&custom_metadata).unwrap_or(Value::Object(Default::default()));
    let c = app.pool.get().await?;
    let prev_sha: Option<String> = c
        .query_opt(
            "SELECT sha256 FROM objects WHERE bucket = $1 AND key = $2",
            &[&bucket, &key],
        )
        .await?
        .map(|r| r.get(0));

    c.execute(
        "INSERT INTO objects (
            bucket, key, sha256, etag, size_bytes, content_type,
            custom_metadata, asset_id, drive_file_id, owner_account_id, trashed_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, NULL, $11)
         ON CONFLICT (bucket, key) DO UPDATE
           SET sha256 = EXCLUDED.sha256,
               etag = EXCLUDED.etag,
               size_bytes = EXCLUDED.size_bytes,
               content_type = EXCLUDED.content_type,
               custom_metadata = EXCLUDED.custom_metadata,
               asset_id = EXCLUDED.asset_id,
               drive_file_id = EXCLUDED.drive_file_id,
               owner_account_id = EXCLUDED.owner_account_id,
               trashed_at = NULL,
               updated_at = EXCLUDED.updated_at",
        &[
            &bucket,
            &key,
            &sha256,
            &etag,
            &(size as i64),
            &content_type,
            &meta_json,
            &asset_id,
            &drive_file_id,
            &principal.account_id,
            &now,
        ],
    )
    .await?;
    drop(c);

    if let Some(old) = prev_sha
        && old != sha256
    {
        gc_unreferenced_blobs(app, &[old]).await?;
    }

    Ok(PutObjectResponse {
        bucket: bucket.to_string(),
        key,
        size: size as i64,
        etag: etag.to_string(),
        sha256: sha256.to_string(),
        content_type,
        asset_id,
        drive_file_id,
    })
}

pub async fn put_object_streaming(
    app: &App,
    principal: &Principal,
    bucket: &str,
    raw_key: &str,
    headers: &HeaderMap,
    body: Body,
) -> ApiResult<PutObjectResponse> {
    let key = normalize_object_key(raw_key).ok_or(ApiError::BadRequest("invalid object key"))?;
    require_bucket(app, principal, bucket, "write").await?;

    let meta = extract_custom_metadata(headers)?;
    let sig_ctx = resolve_chunk_sig_context(app, headers).await?;
    let temp_dir = app.cfg.blobs_dir().join(".incoming");
    let streamed = stream_body_to_temp(
        body,
        headers,
        &temp_dir,
        app.cfg.max_upload,
        sig_ctx.as_ref().map(OwnedChunkSigContext::as_ref).as_ref(),
    )
    .await?;
    let etag = format!("\"{}\"", streamed.md5);
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());

    let res = commit_object_from_temp(
        app,
        principal,
        bucket,
        &key,
        &streamed.path,
        &streamed.sha256,
        &etag,
        streamed.size,
        ct,
        meta,
    )
    .await;
    let _ = tokio::fs::remove_file(&streamed.path).await;
    res
}

pub async fn stat_object(
    app: &App,
    principal: &Principal,
    bucket: &str,
    raw_key: &str,
) -> ApiResult<ObjectInfo> {
    let key = normalize_object_key(raw_key).ok_or(ApiError::NotFound)?;
    principal.require_bucket(bucket, "read")?;
    let c = app.pool.get().await?;
    let row = c
        .query_opt(
            &format!(
                "SELECT {OBJECT_COLS}
                   FROM objects o
                  WHERE o.bucket = $1 AND o.key = $2 AND o.trashed_at IS NULL"
            ),
            &[&bucket, &key],
        )
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(object_from_row(&row))
}

async fn resolve_object_disk_path(app: &App, info: &ObjectInfo) -> ApiResult<PathBuf> {
    if let Some(ref asset_id) = info.asset_id {
        let c = app.pool.get().await?;
        if let Some(row) = c
            .query_opt("SELECT orig_path FROM assets WHERE id = $1", &[asset_id])
            .await?
        {
            let orig: String = row.get(0);
            if let Some(confined) = util::confine(&app.cfg.photos_dir, Path::new(&orig)).await {
                return Ok(confined);
            }
        }
    }
    if !util::is_content_id(&info.sha256) {
        return Err(ApiError::NotFound);
    }
    let blob = app.cfg.blobs_dir().join(&info.sha256);
    if tokio::fs::try_exists(&blob).await.unwrap_or(false) {
        Ok(blob)
    } else {
        Err(ApiError::NotFound)
    }
}

fn inline_safe_mime(mime: &str) -> bool {
    (mime.starts_with("image/") && mime != "image/svg+xml")
        || mime.starts_with("video/")
        || mime.starts_with("audio/")
        || matches!(
            mime,
            "application/pdf"
                | "text/plain; charset=utf-8"
                | "text/plain"
                | "text/csv"
                | "application/json"
        )
}

fn append_object_headers(resp: &mut Response, info: &ObjectInfo) {
    let h = resp.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&info.content_type) {
        h.insert(header::CONTENT_TYPE, v);
    }
    if let Ok(v) = HeaderValue::from_str(&info.etag) {
        h.insert(header::ETAG, v);
    }
    if let Ok(v) = HeaderValue::from_str(&info.updated_at.to_rfc2822()) {
        h.insert(header::LAST_MODIFIED, v);
    }
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Ok(v) = HeaderValue::from_str(&info.sha256) {
        h.insert("x-atlas-sha256", v);
    }
    if let Some(ref aid) = info.asset_id
        && let Ok(v) = HeaderValue::from_str(aid)
    {
        h.insert("x-atlas-asset-id", v);
    }
    for (mk, mv) in &info.metadata {
        if let (Ok(hn), Ok(hv)) = (
            axum::http::HeaderName::from_bytes(format!("x-amz-meta-{mk}").as_bytes()),
            HeaderValue::from_str(mv),
        ) {
            h.insert(hn, hv);
        }
    }

    let file_name = info.key.rsplit('/').next().unwrap_or(&info.key);
    let disp = if inline_safe_mime(&info.content_type) {
        "inline"
    } else {
        "attachment"
    };
    let ascii: String = file_name
        .chars()
        .map(|ch| {
            if ch.is_ascii() && ch != '"' && ch != '\\' && !ch.is_control() {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if let Ok(v) = HeaderValue::from_str(&format!("{disp}; filename=\"{ascii}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
}

/// Serves an object (`GET` or `HEAD`) with zero-copy Range support (`206 Partial Content`),
/// `If-None-Match` (`304 Not Modified`), `If-Match` (`412`), and custom `x-amz-meta-*` headers.
pub async fn serve_object(
    app: &App,
    principal: &Principal,
    bucket: &str,
    raw_key: &str,
    req_headers: HeaderMap,
    head_only: bool,
) -> ApiResult<Response> {
    let info = stat_object(app, principal, bucket, raw_key).await?;

    if let Some(if_match) = req_headers
        .get(header::IF_MATCH)
        .and_then(|v| v.to_str().ok())
        && if_match.trim() != "*"
        && !if_match.split(',').any(|c| c.trim() == info.etag)
    {
        return Ok(StatusCode::PRECONDITION_FAILED.into_response());
    }

    if let Some(inm) = req_headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        && inm
            .split(',')
            .any(|c| c.trim() == info.etag || c.trim() == "*")
    {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        append_object_headers(&mut resp, &info);
        return Ok(resp);
    }

    let disk_path = resolve_object_disk_path(app, &info).await?;

    if head_only {
        let mut resp = StatusCode::OK.into_response();
        append_object_headers(&mut resp, &info);
        if let Ok(v) = HeaderValue::from_str(&info.size.to_string()) {
            resp.headers_mut().insert(header::CONTENT_LENGTH, v);
        }
        return Ok(resp);
    }

    // Forward Range header to ServeFile (strip If-None-Match since we already validated our ETag)
    let mut sf_headers = HeaderMap::new();
    if let Some(range) = req_headers.get(header::RANGE) {
        sf_headers.insert(header::RANGE, range.clone());
    }
    let mut sub_req = Request::new(Body::empty());
    *sub_req.headers_mut() = sf_headers;

    match ServeFile::new(disk_path).oneshot(sub_req).await {
        Ok(resp) if resp.status() != StatusCode::NOT_FOUND => {
            let mut resp = resp.into_response();
            append_object_headers(&mut resp, &info);
            Ok(resp)
        }
        _ => Err(ApiError::NotFound),
    }
}

pub struct ListParams {
    pub prefix: String,
    pub delimiter: Option<String>,
    pub start_after: Option<String>,
    pub max_keys: usize,
    pub search_query: Option<String>,
}

/// UTF-8 byte order follows Unicode scalar order. Increment the last scalar
/// with a successor, skipping the surrogate gap. None means unbounded.
fn prefix_end(prefix: &str) -> Option<String> {
    for (i, ch) in prefix.char_indices().rev() {
        if ch != char::MAX {
            let next = char::from_u32(ch as u32 + 1).unwrap_or('\u{e000}');
            return Some(format!("{}{next}", &prefix[..i]));
        }
    }
    None
}

/// Lists objects in `bucket` using S3 `ListObjectsV2` semantics (`prefix`, `delimiter`,
/// `start_after`/cursor, `max_keys`) plus optional `q` full-text/key search.
pub async fn list_objects(
    app: &App,
    principal: &Principal,
    bucket: &str,
    params: ListParams,
) -> ApiResult<ListObjectsResponse> {
    require_bucket(app, principal, bucket, "read").await?;

    let max_keys = params.max_keys.clamp(1, 1000);
    let prefix = params.prefix.trim_start_matches('/').to_string();
    let c = app.pool.get().await?;

    // Search mode (`?q=...`): matches object key OR extracted PDF/doc text in `drive_files`
    if let Some(ref q_raw) = params.search_query {
        let term = q_raw.trim();
        if term.is_empty() {
            return Ok(ListObjectsResponse {
                bucket: bucket.to_string(),
                prefix,
                delimiter: params.delimiter,
                common_prefixes: vec![],
                objects: vec![],
                is_truncated: false,
                next_cursor: None,
            });
        }
        let like = format!("%{}%", util::like_escape(term));
        let prefix_like = format!("{}%", util::like_escape(&prefix));
        let rows = c
            .query(
                &format!(
                    "SELECT {OBJECT_COLS}, df.text
                       FROM objects o
                       LEFT JOIN drive_files df ON df.id = o.drive_file_id
                      WHERE o.bucket = $1
                        AND o.trashed_at IS NULL
                        AND o.key LIKE $2
                        AND (o.key ILIKE $3 OR df.text ILIKE $3)
                      ORDER BY o.updated_at DESC
                      LIMIT $4"
                ),
                &[&bucket, &prefix_like, &like, &(max_keys as i64)],
            )
            .await?;

        let objects = rows
            .iter()
            .map(|r| {
                let mut obj = object_from_row(r);
                if let Some(txt) = r.get::<_, Option<&str>>(11) {
                    let s = crate::drive::fast_snippet(txt, term);
                    if !s.is_empty() {
                        obj.snippet = Some(s);
                    }
                }
                obj
            })
            .collect();

        return Ok(ListObjectsResponse {
            bucket: bucket.to_string(),
            prefix,
            delimiter: None,
            common_prefixes: vec![],
            objects,
            is_truncated: false,
            next_cursor: None,
        });
    }

    let prefix_like = format!("{}%", util::like_escape(&prefix));
    let after = params.start_after.unwrap_or_default();

    // When no delimiter is used, a single indexed range scan with LIMIT max_keys + 1 suffices.
    let Some(ref delim) = params.delimiter.filter(|d| !d.is_empty()) else {
        let fetch = (max_keys + 1) as i64;
        let rows = c
            .query(
                &format!(
                    "SELECT {OBJECT_COLS}
                       FROM objects o
                      WHERE o.bucket = $1
                        AND o.trashed_at IS NULL
                        AND o.key LIKE $2
                        AND o.key ~>~ $3
                      ORDER BY o.key USING ~<~
                      LIMIT $4"
                ),
                &[&bucket, &prefix_like, &after, &fetch],
            )
            .await?;

        let is_truncated = rows.len() > max_keys;
        let objects: Vec<ObjectInfo> = rows.iter().take(max_keys).map(object_from_row).collect();
        let next_cursor = is_truncated
            .then(|| objects.last().map(|o| o.key.clone()))
            .flatten();
        return Ok(ListObjectsResponse {
            bucket: bucket.to_string(),
            prefix,
            delimiter: None,
            common_prefixes: vec![],
            objects,
            is_truncated,
            next_cursor,
        });
    };

    // Page over visible entries. A query per directory costs a round trip
    // and DISTINCT over all matching keys scans the entire bucket each page.
    // Instead take at most max_keys + 1 seeks in objects_prefix_idx using
    // text_pattern_ops byte order. A file advances by chr(1), the smallest
    // scalar in Postgres text. A directory skips its entire range (a/ -> a0).
    // For an all-U+10FFFF delimiter there is no suffix upper bound, so the
    // starts_with filter skips that group in the index scan.
    let delimiter_end = prefix_end(delim);
    let common = after
        .strip_prefix(&prefix)
        .and_then(|tail| tail.find(delim))
        .map(|i| &after[..prefix.len() + i + delim.len()]);
    let initial = common.unwrap_or(&after);
    let resume = if common.is_some() {
        prefix_end(initial).unwrap_or_else(|| initial.to_owned())
    } else {
        format!("{initial}\u{1}")
    };
    let rows = c
        .query(
            &format!(
                "WITH RECURSIVE page(entry, grouped, resume, depth) AS (
                     SELECT $3::text, $8::boolean, $9::text, 0
                     UNION ALL
                     SELECT CASE WHEN cut = 0 THEN key
                                 ELSE left(key, length($4) + cut + length($5) - 1) END,
                            cut > 0,
                            CASE WHEN cut = 0 THEN key || chr(1)
                                 ELSE left(key, length($4) + cut - 1) || $7::text END,
                            depth + 1
                       FROM page p
                       CROSS JOIN LATERAL (
                           SELECT key, strpos(substr(key, length($4) + 1), $5) AS cut
                             FROM objects
                            WHERE bucket = $1 AND trashed_at IS NULL
                              AND key LIKE $2 AND key ~>=~ p.resume
                              AND (NOT p.grouped OR NOT starts_with(key, p.entry))
                            ORDER BY key USING ~<~ LIMIT 1
                       ) next_key
                      WHERE p.depth < $6
                 )
                 SELECT {OBJECT_COLS}, p.entry, p.grouped
                   FROM page p
                   LEFT JOIN objects o ON NOT p.grouped AND o.bucket = $1
                          AND o.key = p.entry AND o.trashed_at IS NULL
                  WHERE p.depth > 0 ORDER BY p.depth"
            ),
            &[
                &bucket,
                &prefix_like,
                &initial,
                &prefix,
                &delim,
                &((max_keys + 1) as i32),
                &delimiter_end.as_deref().unwrap_or(delim),
                &common.is_some(),
                &resume,
            ],
        )
        .await?;
    let mut common_prefixes = Vec::new();
    let mut objects = Vec::new();
    for row in rows.iter().take(max_keys) {
        if row.get("grouped") {
            common_prefixes.push(row.get("entry"));
        } else {
            objects.push(object_from_row(row));
        }
    }
    let is_truncated = rows.len() > max_keys;
    let next_cursor = is_truncated.then(|| rows[max_keys - 1].get("entry"));
    Ok(ListObjectsResponse {
        bucket: bucket.to_string(),
        prefix,
        delimiter: Some(delim.clone()),
        common_prefixes,
        objects,
        is_truncated,
        next_cursor,
    })
}

/// Server-side zero-reupload `CopyObject` across or within buckets.
pub async fn copy_object(
    app: &App,
    principal: &Principal,
    src_bucket: &str,
    raw_src_key: &str,
    dst_bucket: &str,
    raw_dst_key: &str,
    metadata_override: Option<BTreeMap<String, String>>,
) -> ApiResult<PutObjectResponse> {
    let src_info = stat_object(app, principal, src_bucket, raw_src_key).await?;
    let dst_key =
        normalize_object_key(raw_dst_key).ok_or(ApiError::BadRequest("invalid destination key"))?;
    principal.require_bucket(dst_bucket, "write")?;
    enforce_quotas(app, principal, dst_bucket, src_info.size.max(0) as u64).await?;

    let src_disk = resolve_object_disk_path(app, &src_info).await?;

    // Ensure blob exists if copying an asset from `media` into a non-media bucket
    let asset_id = if dst_bucket == "media" {
        if src_info.asset_id.is_some() {
            src_info.asset_id.clone()
        } else {
            ingest_media_bucket_object(
                app,
                &dst_key,
                &src_info.sha256,
                src_info.size.max(0) as u64,
                &src_disk,
                None,
            )
            .await?
        }
    } else {
        let blob_dest = app.cfg.blobs_dir().join(&src_info.sha256);
        if !tokio::fs::try_exists(&blob_dest).await.unwrap_or(false) {
            tokio::fs::create_dir_all(app.cfg.blobs_dir()).await?;
            if tokio::fs::hard_link(&src_disk, &blob_dest).await.is_err() {
                let tmp = app.cfg.blobs_dir().join(util::temp_name("copy"));
                tokio::fs::copy(&src_disk, &tmp).await?;
                tokio::fs::rename(&tmp, &blob_dest).await?;
            }
        }
        None
    };

    let now = Utc::now();
    let drive_file_id = if dst_bucket == "files" {
        sync_files_object_to_drive(
            app,
            &dst_key,
            &src_info.sha256,
            src_info.size,
            &src_info.content_type,
            now,
        )
        .await?
    } else {
        None
    };

    let meta = metadata_override.unwrap_or(src_info.metadata);
    let meta_json = serde_json::to_value(&meta).unwrap_or(Value::Object(Default::default()));

    let c = app.pool.get().await?;
    c.execute(
        "INSERT INTO objects (
            bucket, key, sha256, etag, size_bytes, content_type,
            custom_metadata, asset_id, drive_file_id, owner_account_id, trashed_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, NULL, $11)
         ON CONFLICT (bucket, key) DO UPDATE
           SET sha256 = EXCLUDED.sha256,
               etag = EXCLUDED.etag,
               size_bytes = EXCLUDED.size_bytes,
               content_type = EXCLUDED.content_type,
               custom_metadata = EXCLUDED.custom_metadata,
               asset_id = EXCLUDED.asset_id,
               drive_file_id = EXCLUDED.drive_file_id,
               owner_account_id = EXCLUDED.owner_account_id,
               trashed_at = NULL,
               updated_at = EXCLUDED.updated_at",
        &[
            &dst_bucket,
            &dst_key,
            &src_info.sha256,
            &src_info.etag,
            &src_info.size,
            &src_info.content_type,
            &meta_json,
            &asset_id,
            &drive_file_id,
            &principal.account_id,
            &now,
        ],
    )
    .await?;

    Ok(PutObjectResponse {
        bucket: dst_bucket.to_string(),
        key: dst_key,
        size: src_info.size,
        etag: src_info.etag,
        sha256: src_info.sha256,
        content_type: src_info.content_type,
        asset_id,
        drive_file_id,
    })
}

/// Deletes one or more objects from `bucket`, syncing `drive_files` if `bucket == "files"`,
/// and garbage-collecting unreferenced content-addressed blobs.
pub async fn delete_objects(
    app: &App,
    principal: &Principal,
    bucket: &str,
    raw_keys: &[String],
) -> ApiResult<Vec<String>> {
    principal.require_bucket(bucket, "delete")?;
    if raw_keys.len() > 1000 {
        return Err(ApiError::BadRequest("at most 1000 keys per batch delete"));
    }
    let clean_keys: Vec<String> = raw_keys
        .iter()
        .filter_map(|k| normalize_object_key(k))
        .collect();
    if clean_keys.is_empty() {
        return Ok(vec![]);
    }

    let c = app.pool.get().await?;
    let rows = c
        .query(
            "DELETE FROM objects
              WHERE bucket = $1 AND key = ANY($2)
              RETURNING key, sha256, drive_file_id",
            &[&bucket, &clean_keys],
        )
        .await?;

    let mut deleted_keys = Vec::with_capacity(rows.len());
    let mut candidate_hashes = Vec::with_capacity(rows.len());
    let mut drive_ids = Vec::new();
    for r in rows {
        deleted_keys.push(r.get::<_, String>(0));
        candidate_hashes.push(r.get::<_, String>(1));
        if let Some(df_id) = r.get::<_, Option<i64>>(2) {
            drive_ids.push(df_id);
        }
    }

    if !drive_ids.is_empty() {
        let owners: Vec<String> = drive_ids.iter().map(i64::to_string).collect();
        c.execute(
            "DELETE FROM ingest_jobs WHERE owner_type = 'drive_file' AND owner_id = ANY($1)",
            &[&owners],
        )
        .await?;
        c.execute("DELETE FROM drive_files WHERE id = ANY($1)", &[&drive_ids])
            .await?;
    }
    drop(c);

    gc_unreferenced_blobs(app, &candidate_hashes).await?;
    Ok(deleted_keys)
}

/// Removes content-addressed blobs from `<blobs_dir>` ONLY when neither `objects`
/// (across all buckets) nor `drive_files` references their SHA-256 anymore.
pub async fn gc_unreferenced_blobs(app: &App, hashes: &[String]) -> ApiResult<()> {
    if hashes.is_empty() {
        return Ok(());
    }
    let c = app.pool.get().await?;
    let referenced: BTreeSet<String> = c
        .query(
            "SELECT hash FROM drive_files WHERE hash = ANY($1)
             UNION
             SELECT sha256 FROM objects WHERE sha256 = ANY($1)",
            &[&hashes],
        )
        .await?
        .iter()
        .map(|r| r.get(0))
        .collect();
    drop(c);

    for hash in hashes {
        if !referenced.contains(hash) && util::is_content_id(hash) {
            let _ = tokio::fs::remove_file(app.cfg.blobs_dir().join(hash)).await;
            let _ = tokio::fs::remove_file(app.cfg.drive_thumbs_dir().join(format!("{hash}.webp")))
                .await;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/support/aws_chunked.rs"]
mod aws_chunked;

#[cfg(test)]
mod tests {
    use super::aws_chunked::build_signed_aws_chunked;
    use super::*;
    use atlas_common::crypto::{md5_hex, sha256_hex};
    use bytes::Bytes;

    #[test]
    fn directory_range_bound_handles_unicode() {
        assert_eq!(prefix_end("a/").as_deref(), Some("a0"));
        assert_eq!(prefix_end("é\u{d7ff}").as_deref(), Some("é\u{e000}"));
        assert_eq!(prefix_end("x\u{10ffff}").as_deref(), Some("y"));
        assert!(prefix_end("\u{10ffff}").is_none());
    }

    fn fragmented_body(raw: &[u8], frame_size: usize) -> Body {
        let frames: Vec<Result<Bytes, std::io::Error>> = raw
            .chunks(frame_size)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        Body::from_stream(futures_util::stream::iter(frames))
    }

    fn test_temp_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "atlas-s3-chunked-{name}-{}",
            util::temp_name("dir")
        ))
    }

    #[tokio::test]
    async fn streams_and_verifies_multi_chunk_signed_aws_chunked() {
        let signing_key = derive_signing_key("secret-key", "20261219", "us-east-1", "s3");
        let seed_sig = sha256_hex(b"seed-signature");
        let ctx = ChunkSigContext {
            signing_key: &signing_key,
            amz_date: "20261219T120000Z",
            scope_str: "20261219/us-east-1/s3/aws4_request",
            seed_signature: &seed_sig,
        };

        let part1 = b"Hello, streaming ";
        let part2 = b"aws-chunked ";
        let part3 = b"world with SigV4 verification!";
        let wire = build_signed_aws_chunked(&ctx, &[part1, part2, part3]);

        let mut expected_plain = Vec::new();
        expected_plain.extend_from_slice(part1);
        expected_plain.extend_from_slice(part2);
        expected_plain.extend_from_slice(part3);

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-amz-content-sha256",
            HeaderValue::from_static(STREAMING_SHA256_PAYLOAD),
        );

        let dir = test_temp_dir("signed-ok");
        // Feed 3-byte frames to exercise splitting across headers, payloads, and CRLFs.
        let streamed = stream_body_to_temp(
            fragmented_body(&wire, 3),
            &headers,
            &dir,
            1024 * 1024,
            Some(&ctx),
        )
        .await
        .expect("valid signed aws-chunked stream should succeed");

        assert_eq!(streamed.size, expected_plain.len() as u64);
        assert_eq!(streamed.sha256, sha256_hex(&expected_plain));
        assert_eq!(streamed.md5, md5_hex(&expected_plain));
        let on_disk = tokio::fs::read(&streamed.path).await.unwrap();
        assert_eq!(on_disk, expected_plain);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn rejects_invalid_chunk_signature_and_cleans_up_temp_file() {
        let signing_key = derive_signing_key("secret-key", "20261219", "us-east-1", "s3");
        let seed_sig = sha256_hex(b"seed-signature");
        let ctx = ChunkSigContext {
            signing_key: &signing_key,
            amz_date: "20261219T120000Z",
            scope_str: "20261219/us-east-1/s3/aws4_request",
            seed_signature: &seed_sig,
        };

        // Tamper with a chunk signature
        let mut wire = build_signed_aws_chunked(&ctx, &[b"chunk-one", b"chunk-two"]);
        let sig_pos = wire
            .windows(b"chunk-signature=".len())
            .position(|w| w == b"chunk-signature=")
            .unwrap()
            + b"chunk-signature=".len();
        wire[sig_pos] = if wire[sig_pos] == b'0' { b'1' } else { b'0' };

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-amz-content-sha256",
            HeaderValue::from_static(STREAMING_SHA256_PAYLOAD),
        );

        let dir = test_temp_dir("signed-bad");
        let err = stream_body_to_temp(
            fragmented_body(&wire, 5),
            &headers,
            &dir,
            1024 * 1024,
            Some(&ctx),
        )
        .await
        .err()
        .expect("tampered chunk signature must fail");

        assert!(
            matches!(err, ApiError::Forbidden("SignatureDoesNotMatch")),
            "expected 403 SignatureDoesNotMatch, got {err:?}"
        );

        // Temp file must have been removed on failure
        let mut entries = tokio::fs::read_dir(&dir).await.unwrap();
        assert!(entries.next_entry().await.unwrap().is_none());

        // Missing sig_ctx when STREAMING-AWS4-HMAC-SHA256-PAYLOAD is set must also fail with 403
        let valid_wire = build_signed_aws_chunked(&ctx, &[b"hello"]);
        let err_missing =
            stream_body_to_temp(Body::from(valid_wire), &headers, &dir, 1024 * 1024, None)
                .await
                .err()
                .expect("signed streaming without sig_ctx must fail");
        assert!(matches!(
            err_missing,
            ApiError::Forbidden("SignatureDoesNotMatch")
        ));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn streams_unsigned_aws_chunked_with_trailers() {
        let wire = b"5\r\nhello\r\n6\r\n world\r\n0\r\nx-amz-checksum-crc32:DUoRhQ==\r\n\r\n";

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-amz-content-sha256",
            HeaderValue::from_static(STREAMING_UNSIGNED_PAYLOAD_TRAILER),
        );
        headers.insert(
            header::CONTENT_ENCODING,
            HeaderValue::from_static("aws-chunked"),
        );

        let dir = test_temp_dir("unsigned-ok");
        // Feed 1 byte at a time to thoroughly test boundary handling
        let streamed =
            stream_body_to_temp(fragmented_body(wire, 1), &headers, &dir, 1024 * 1024, None)
                .await
                .expect("unsigned aws-chunked with trailers should succeed");

        assert_eq!(streamed.size, 11);
        assert_eq!(streamed.sha256, sha256_hex(b"hello world"));
        assert_eq!(streamed.md5, md5_hex(b"hello world"));
        let on_disk = tokio::fs::read(&streamed.path).await.unwrap();
        assert_eq!(on_disk, b"hello world");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
