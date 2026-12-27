//! Stream private service output to a new file without overwriting existing data.
use std::path::Path;

use anyhow::{Context, Result, ensure};
use atlas_common::crypto::{generate_prefixed_id, hex_encode};
use nix::{errno::Errno, sys::statvfs::statvfs};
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

fn output_parent(dest: &Path) -> &Path {
    dest.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// An output may have several missing parent directories. Inspect the
/// closest existing ancestor on the destination filesystem, without writing
/// anything. This is a snapshot, so writes can still fail if space changes.
pub(super) fn check_space(dest: &Path, required: u128, all: bool) -> Result<()> {
    let parent = std::path::absolute(output_parent(dest))?;
    let mut existing = parent.as_path();
    let stats = loop {
        match statvfs(existing) {
            Ok(stats) => break stats,
            Err(Errno::ENOENT) => {
                existing = existing
                    .parent()
                    .context("output has no existing ancestor")?;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("check free space at {}", existing.display()));
            }
        }
    };
    let available = u128::from(stats.blocks_available()) * u128::from(stats.fragment_size());
    require_space(&parent, required, available, all)
}

fn require_space(parent: &Path, required: u128, available: u128, all: bool) -> Result<()> {
    ensure!(
        required <= available,
        "insufficient space in {}. Download requires {required} bytes, {available} bytes free. {}",
        parent.display(),
        if all {
            "Select one file by path instead of --all or use --out on another filesystem."
        } else {
            "Free space or use --out on another filesystem."
        }
    );
    Ok(())
}

pub(super) async fn save(
    request: RequestBuilder,
    dest: &Path,
    expect: Expect<'_>,
) -> Result<Value> {
    let parent = output_parent(dest);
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
            let bytes = resp.content_length();
            if let Some(size) = bytes {
                check_space(dest, u128::from(size), false)?;
            }
            bytes
        }
    };
    fs::create_dir_all(parent).await?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_fit_is_allowed_and_insufficient_space_shows_both_sizes() {
        let path = Path::new("/output");
        assert!(require_space(path, 42, 42, false).is_ok());
        let message = require_space(path, 43, 42, true).unwrap_err().to_string();
        for detail in ["/output", "43 bytes", "42 bytes free", "one file", "--out"] {
            assert!(message.contains(detail), "{message}");
        }
        let huge = u128::from(u64::MAX) + 1;
        assert!(require_space(path, huge, u128::from(u64::MAX), true).is_err());
    }
}
