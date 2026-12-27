//! Stream private service output to a new file without overwriting existing data.
use std::path::Path;

use anyhow::{Context, Result, ensure};
use atlas_common::crypto::{generate_prefixed_id, hex_encode};
use reqwest::{RequestBuilder, header::CONTENT_TYPE};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;

use crate::client::check_response;

pub(super) enum Expect<'a> {
    Artifact { bytes: u64, sha256: &'a str },
    Media(&'a str),
}

pub(super) async fn save(
    request: RequestBuilder,
    dest: &Path,
    expect: Expect<'_>,
) -> Result<Value> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).await?;
    ensure!(
        !dest.try_exists()?,
        "destination already exists: {}",
        dest.display()
    );
    let mut resp = check_response(request.send().await?).await?;
    let limit = match expect {
        Expect::Artifact { bytes, .. } => Some(bytes),
        Expect::Media(mime) => {
            let actual = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.split(';').next())
                .unwrap_or_default()
                .trim();
            ensure!(
                actual.eq_ignore_ascii_case(mime),
                "expected a {mime} response"
            );
            resp.content_length()
        }
    };
    let tmp = parent.join(format!(
        ".atlas-{}.partial",
        generate_prefixed_id("download", 12)?
    ));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .await?;
    let result: Result<Value> = async {
        let mut size = 0;
        let mut hash = Sha256::new();
        while let Some(chunk) = resp.chunk().await? {
            size += chunk.len() as u64;
            ensure!(
                limit.is_none_or(|n| size <= n),
                "output larger than declared"
            );
            hash.update(&chunk);
            f.write_all(&chunk).await?;
        }
        let digest = hex_encode(&hash.finalize());
        ensure!(
            size > 0 && limit.is_none_or(|n| n == size),
            "output size mismatch"
        );
        if let Expect::Artifact { sha256, .. } = expect {
            ensure!(
                digest.eq_ignore_ascii_case(sha256),
                "output SHA-256 mismatch for {}",
                dest.display()
            );
        }
        f.sync_all().await?;
        // A concurrent writer wins over this download.
        fs::hard_link(&tmp, dest)
            .await
            .context("publish downloaded output")?;
        Ok(json!({"path":dest, "bytes":size, "sha256":digest}))
    }
    .await;
    drop(f);
    let cleaned = fs::remove_file(&tmp).await;
    let summary = result?;
    cleaned?;
    Ok(summary)
}
