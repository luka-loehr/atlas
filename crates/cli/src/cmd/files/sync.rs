//! Directory sync with one comparison path for plans and actual transfers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use atlas_common::models::ObjectInfo;
use atlas_common::validate::{normalize_object_key, uri_encode};
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde::Serialize;

use super::{
    RemotePath, batch_delete_keys, collect_local_files, is_remote_arg, list_directory,
    normalize_prefix_dir, safe_join_local,
};
use crate::client::{AtlasClient, DEFAULT_MULTIPART_THRESHOLD_MB, hash_file_sha256};
use crate::sanitize::sanitize_for_tty;
use crate::{GREEN, RESET};

#[derive(clap::Args)]
pub(super) struct Args {
    /// Source (local directory or remote bucket/directory)
    src: String,
    /// Destination (remote bucket/directory or local directory)
    dst: String,
    /// Delete destination files missing at the source, after successful transfers
    #[arg(long)]
    delete: bool,
    /// Print planned operations without modifying either side
    #[arg(long)]
    dry_run: bool,
    /// Require remote SHA-256 on downloads and check uploads with a separate stat
    #[arg(long)]
    verify: bool,
    /// Concurrent file checks and transfers
    #[arg(short = 'j', long, default_value_t = 8, value_parser = clap::value_parser!(u8).range(1..=32))]
    jobs: u8,
    /// Print one sorted JSON report with reasons, counts and bytes
    #[arg(long)]
    json: bool,
}

#[derive(Serialize)]
struct Change {
    action: &'static str,
    path: String,
    bytes: u64,
    reason: &'static str,
}

#[derive(Serialize)]
struct Report<'a> {
    source: &'a str,
    destination: &'a str,
    dry_run: bool,
    transfers: usize,
    transfer_bytes: u64,
    unchanged: usize,
    deletes: usize,
    delete_bytes: u64,
    changes: Vec<Change>,
}

struct Candidate {
    rel: String,
    path: PathBuf,
    object: Option<ObjectInfo>,
}

/// Stop admitting work at the first error. Dropping an in-flight transfer
/// would skip its temporary file cleanup or multipart abort.
async fn sync_transfers<F, T>(
    mut queued: impl Iterator<Item = F>,
    concurrency: usize,
) -> Result<Vec<T>>
where
    F: Future<Output = Result<Option<T>>>,
{
    let mut active: FuturesUnordered<_> = queued.by_ref().take(concurrency).collect();
    let mut results = Vec::new();
    while let Some(outcome) = active.next().await {
        match outcome {
            Ok(Some(result)) => results.push(result),
            Ok(None) => {}
            Err(first) => {
                while active.next().await.is_some() {}
                return Err(first);
            }
        }
        if let Some(next) = queued.next() {
            active.push(next);
        }
    }
    Ok(results)
}

/// Matching sizes alone are inconclusive. A missing digest requires a
/// transfer, and a digest is only computed locally for equal sizes.
async fn difference(
    path: &Path,
    size: Option<u64>,
    object: Option<&ObjectInfo>,
) -> Result<Option<&'static str>> {
    let (Some(size), Some(obj)) = (size, object) else {
        return Ok(Some("missing"));
    };
    if size != obj.size as u64 {
        return Ok(Some("size"));
    }
    if obj.sha256.is_empty() {
        return Ok(Some("missing_sha256"));
    }
    let (digest, bytes) = hash_file_sha256(path).await?;
    ensure!(
        bytes == size,
        "file changed during comparison: {}",
        path.display()
    );
    Ok((!obj.sha256.eq_ignore_ascii_case(&digest)).then_some("sha256"))
}

async fn transfer(
    client: &AtlasClient,
    args: &Args,
    bucket: &str,
    prefix: &str,
    file: Candidate,
    upload: bool,
) -> Result<Option<Change>> {
    let Candidate { rel, path, object } = file;
    let local_size = match tokio::fs::symlink_metadata(&path).await {
        Ok(meta) => {
            ensure!(meta.is_file(), "not a regular file: {}", path.display());
            Some(meta.len())
        }
        Err(e) if !upload && e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("cannot stat {}", path.display())),
    };
    let Some(reason) = difference(&path, local_size, object.as_ref()).await? else {
        return Ok(None);
    };
    let key = format!("{prefix}{rel}");
    let (action, bytes) = if upload {
        let size = local_size.context("missing upload source")?;
        if !args.dry_run {
            let summary = client
                .put_file(
                    bucket,
                    &key,
                    &path,
                    None,
                    &BTreeMap::new(),
                    DEFAULT_MULTIPART_THRESHOLD_MB * 1024 * 1024,
                )
                .await?;
            ensure!(
                summary.size == size,
                "file changed during upload: {}",
                path.display()
            );
            if args.verify {
                let stat_path = format!("/v1/buckets/{bucket}/stat/{}", uri_encode(&key, false));
                let stored: ObjectInfo = client.get_json(&stat_path).await?;
                ensure!(
                    stored.bucket == bucket
                        && stored.key == key
                        && stored.size as u64 == size
                        && stored.sha256.eq_ignore_ascii_case(&summary.sha256),
                    "upload verification failed for s3://{bucket}/{key}"
                );
            }
        }
        ("upload", size)
    } else {
        let obj = object.context("missing download source")?;
        if !args.dry_run {
            client.get_listed_object(&obj, &path).await?;
        }
        ("download", obj.size as u64)
    };
    if !args.json {
        let remote = format!("s3://{bucket}/{key}");
        let local = path.to_string_lossy();
        let (src, dst) = if upload {
            (local.as_ref(), remote.as_str())
        } else {
            (remote.as_str(), local.as_ref())
        };
        let label = if args.dry_run {
            format!("[dry-run] {action}")
        } else {
            format!("{GREEN}{action}{RESET}")
        };
        println!(
            "{label} {} -> {}",
            sanitize_for_tty(src),
            sanitize_for_tty(dst)
        );
    }
    Ok(Some(Change {
        action,
        path: rel,
        bytes,
        reason,
    }))
}

fn deletion(rel: String, bytes: u64) -> Change {
    Change {
        action: "delete",
        path: rel,
        bytes,
        reason: "destination_only",
    }
}

fn sum_bytes(changes: &[Change]) -> Result<u64> {
    changes.iter().try_fold(0u64, |sum, change| {
        sum.checked_add(change.bytes)
            .context("total size exceeds u64")
    })
}

pub(super) async fn run(client: &AtlasClient, args: Args) -> Result<()> {
    let (root, remote, upload) = match (is_remote_arg(&args.src), is_remote_arg(&args.dst)) {
        (false, true) => (Path::new(&args.src), RemotePath::parse(&args.dst)?, true),
        (true, false) => (Path::new(&args.dst), RemotePath::parse(&args.src)?, false),
        _ => bail!("sync requires one local directory and one remote bucket/prefix"),
    };
    if upload || root.try_exists()? {
        ensure!(
            root.is_dir(),
            "expected a local directory: {}",
            root.display()
        );
    }
    let prefix = normalize_prefix_dir(&remote.key);
    let bucket = &remote.bucket;
    let mut remote_files = BTreeMap::new();
    for obj in list_directory(client, bucket, &prefix).await? {
        // Folder marker objects have no local file counterpart.
        if obj.key.ends_with('/') {
            continue;
        }
        if !upload && args.verify {
            ensure!(
                !obj.sha256.is_empty(),
                "missing SHA-256 for s3://{bucket}/{}",
                obj.key
            );
        }
        let rel = obj.key[prefix.len()..].to_owned();
        ensure!(
            remote_files.insert(rel, obj).is_none(),
            "duplicate object in listing for s3://{bucket}/{prefix}"
        );
    }

    // Snapshot destination-only paths before transferring. Files created
    // locally after this point must never enter the deletion set.
    let mut deletes = Vec::new();
    let mut files = Vec::new();
    if upload {
        for (rel, path) in collect_local_files(root)? {
            let key = format!("{prefix}{rel}");
            ensure!(
                normalize_object_key(&key).as_deref() == Some(&key),
                "invalid object key: {key}"
            );
            let object = remote_files.remove(&rel);
            files.push(Candidate { rel, path, object });
        }
        if args.delete {
            deletes.extend(
                remote_files
                    .into_iter()
                    .map(|(rel, obj)| deletion(rel, obj.size as u64)),
            );
        }
    } else {
        if args.delete && root.is_dir() {
            for (rel, path) in collect_local_files(root)? {
                if !remote_files.contains_key(&rel) {
                    deletes.push(deletion(rel, std::fs::metadata(path)?.len()));
                }
            }
        }
        for (rel, obj) in remote_files {
            let path = safe_join_local(root, &rel)?;
            files.push(Candidate {
                rel,
                path,
                object: Some(obj),
            });
        }
        if !args.dry_run {
            tokio::fs::create_dir_all(root).await?;
        }
    }

    let total = files.len();
    let mut changes = sync_transfers(
        files
            .into_iter()
            .map(|file| transfer(client, &args, bucket, &prefix, file, upload)),
        args.jobs as usize,
    )
    .await?;
    let transfers = changes.len();
    let unchanged = total - transfers;
    let transfer_bytes = sum_bytes(&changes)?;
    let delete_bytes = sum_bytes(&deletes)?;

    if upload && !args.dry_run {
        let keys: Vec<_> = deletes
            .iter()
            .map(|d| format!("{prefix}{}", d.path))
            .collect();
        let deleted = batch_delete_keys(client, bucket, &keys).await?;
        ensure!(
            deleted == keys.len(),
            "server confirmed only {deleted} of {} deletions",
            keys.len()
        );
    }
    for change in &deletes {
        if !upload && !args.dry_run {
            let path = root.join(&change.path);
            tokio::fs::remove_file(&path)
                .await
                .with_context(|| format!("cannot delete {}", path.display()))?;
        }
        if !args.json {
            let label = if args.dry_run {
                "[dry-run] delete"
            } else {
                "delete"
            };
            let target = if upload {
                format!("s3://{bucket}/{prefix}{}", change.path)
            } else {
                root.join(&change.path).display().to_string()
            };
            println!("{label} {}", sanitize_for_tty(&target));
        }
    }
    let deleted = deletes.len();
    if args.json {
        changes.extend(deletes);
        changes.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        return crate::cmd::print_json(
            &Report {
                source: &args.src,
                destination: &args.dst,
                dry_run: args.dry_run,
                transfers,
                transfer_bytes,
                unchanged,
                deletes: deleted,
                delete_bytes,
                changes,
            },
            false,
        );
    }
    let label = if args.dry_run {
        "sync plan"
    } else {
        "sync complete"
    };
    let action = if upload { "uploaded" } else { "downloaded" };
    println!("{label}: {transfers} {action}, {unchanged} unchanged, {deleted} deleted");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn sync_drains_active_transfers_without_admitting_more_after_an_error() {
        let finish = tokio::sync::Notify::new();
        let drained = std::cell::Cell::new(false);
        let transfers = (0..3).map(|i| {
            let finish = &finish;
            let drained = &drained;
            async move {
                match i {
                    0 => {
                        finish.notified().await;
                        drained.set(true);
                        bail!("second failure")
                    }
                    1 => {
                        finish.notify_one();
                        bail!("first failure")
                    }
                    _ => panic!("a new transfer was started after the first error"),
                }
            }
        });
        let error = sync_transfers::<_, bool>(transfers, 2).await.unwrap_err();
        assert_eq!(error.to_string(), "first failure");
        assert!(drained.get());
    }

    #[tokio::test]
    async fn sync_counts_all_completed_and_skipped_transfers() {
        let transfers = (0..7).map(|n| async move { Ok((n % 2 == 0).then_some(n)) });
        let mut done = sync_transfers(transfers, 2).await.unwrap();
        done.sort_unstable();
        assert_eq!(done, [0, 2, 4, 6]);
    }
}
