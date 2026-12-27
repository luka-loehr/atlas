//! Bucket inventories and directory usage. Every recursive operation shares
//! the same pagination and validates its scope before acting on the results.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashSet};

use anyhow::{Context, Result, ensure};
use atlas_common::models::{ListObjectsResponse, ObjectInfo};
use atlas_common::validate::{normalize_object_key, uri_encode};
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::{RemotePath, normalize_prefix_dir};
use crate::client::AtlasClient;
use crate::cmd::buckets::list_buckets;
use crate::sanitize::{format_bytes, format_i64_bytes, sanitize_for_tty};
use crate::{DIM, RESET};

async fn list_page(
    client: &AtlasClient,
    bucket: &str,
    prefix: &str,
    recursive: bool,
    limit: u32,
    cursor: Option<&str>,
) -> Result<ListObjectsResponse> {
    let mut path = format!(
        "/v1/buckets/{}/objects?limit={limit}",
        uri_encode(bucket, true)
    );
    if !prefix.is_empty() {
        path.push_str(&format!("&prefix={}", uri_encode(prefix, true)));
    }
    if !recursive {
        path.push_str("&delimiter=%2F");
    }
    if let Some(cursor) = cursor {
        path.push_str(&format!("&cursor={}", uri_encode(cursor, true)));
    }
    let page: ListObjectsResponse = client.get_json(&path).await?;
    ensure!(
        page.bucket == bucket
            && page.prefix == prefix
            && page.delimiter.as_deref() == (!recursive).then_some("/")
            && (!recursive || page.common_prefixes.is_empty())
            && page
                .common_prefixes
                .iter()
                .all(|p| p.starts_with(prefix) && p.ends_with('/')),
        "server returned a different listing scope for s3://{bucket}/{prefix}"
    );
    for obj in &page.objects {
        ensure!(
            obj.bucket == bucket
                && obj.key.starts_with(prefix)
                && normalize_object_key(&obj.key).as_deref() == Some(&obj.key)
                && obj.size >= 0,
            "invalid object in listing for s3://{bucket}/{prefix}: {}",
            obj.key
        );
    }
    Ok(page)
}

/// Keep one page of metadata in memory for usage summaries. Cursors are
/// opaque and cannot be compared in local string order across collations.
async fn scan(
    client: &AtlasClient,
    bucket: &str,
    prefix: &str,
    recursive: bool,
    mut cursor: Option<String>,
    mut visit: impl FnMut(ListObjectsResponse) -> Result<()>,
) -> Result<()> {
    let mut seen: HashSet<_> = cursor.iter().cloned().collect();
    loop {
        let mut page =
            list_page(client, bucket, prefix, recursive, 1000, cursor.as_deref()).await?;
        if !page.is_truncated {
            return visit(page);
        }
        let next = page
            .next_cursor
            .take()
            .filter(|s| !s.is_empty())
            .context("incomplete listing: server omitted the next cursor")?;
        ensure!(
            seen.insert(next.clone()),
            "incomplete listing: server repeated a cursor"
        );
        visit(page)?;
        cursor = Some(next);
    }
}

pub(super) async fn list_directory(
    client: &AtlasClient,
    bucket: &str,
    directory: &str,
) -> Result<Vec<ObjectInfo>> {
    let mut objects = Vec::new();
    scan(
        client,
        bucket,
        &normalize_prefix_dir(directory),
        true,
        None,
        |page| {
            objects.extend(page.objects);
            Ok(())
        },
    )
    .await?;
    Ok(objects)
}

pub(super) async fn cmd_ls(
    client: &AtlasClient,
    target: Option<String>,
    recursive: bool,
    limit: Option<u32>,
    all: bool,
    cursor: Option<String>,
    json: bool,
) -> Result<()> {
    let Some(target) = target else {
        return list_buckets(client, json).await;
    };
    let remote = RemotePath::parse(&target)?;
    let res = if all {
        let mut objects = Vec::new();
        let mut common_prefixes = Vec::new();
        scan(
            client,
            &remote.bucket,
            &remote.key,
            recursive,
            cursor,
            |page| {
                common_prefixes.extend(page.common_prefixes);
                objects.extend(page.objects);
                Ok(())
            },
        )
        .await?;
        ListObjectsResponse {
            bucket: remote.bucket,
            prefix: remote.key,
            delimiter: (!recursive).then(|| "/".to_owned()),
            common_prefixes,
            objects,
            is_truncated: false,
            next_cursor: None,
        }
    } else {
        list_page(
            client,
            &remote.bucket,
            &remote.key,
            recursive,
            limit.unwrap_or(1000),
            cursor.as_deref(),
        )
        .await?
    };
    if json {
        return crate::cmd::print_json(&res, false);
    }
    if res.common_prefixes.is_empty() && res.objects.is_empty() {
        println!("(empty)");
    }
    for prefix in &res.common_prefixes {
        println!(
            "{:>10}  {}/",
            "DIR",
            sanitize_for_tty(prefix.trim_end_matches('/'))
        );
    }
    for obj in &res.objects {
        println!(
            "{:>10}  {}  {}",
            format_i64_bytes(obj.size),
            obj.updated_at.format("%Y-%m-%d %H:%M"),
            sanitize_for_tty(&obj.key)
        );
    }
    if res.is_truncated {
        println!("{DIM}(truncated, use --all to fetch every page){RESET}");
    }
    Ok(())
}

#[derive(Default, Serialize)]
struct Usage {
    objects: u64,
    bytes: u64,
    latest: Option<DateTime<Utc>>,
}

impl Usage {
    fn add(&mut self, obj: &ObjectInfo) -> Result<()> {
        self.objects += 1;
        self.bytes = self
            .bytes
            .checked_add(obj.size as u64)
            .context("total size exceeds u64")?;
        self.latest = self.latest.max(Some(obj.updated_at));
        Ok(())
    }
}

#[derive(Serialize)]
struct Group {
    prefix: String,
    #[serde(flatten)]
    usage: Usage,
}

#[derive(Serialize, PartialOrd, Ord, PartialEq, Eq)]
struct Largest {
    bytes: Reverse<u64>,
    key: String,
    updated_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct Report {
    bucket: String,
    prefix: String,
    total: Usage,
    groups: Vec<Group>,
    largest: Vec<Largest>,
}

fn group_prefix<'a>(key: &'a str, root: &str, depth: u8) -> &'a str {
    let end = key[root.len()..]
        .match_indices('/')
        .take(depth as usize)
        .last()
        .map_or(0, |(idx, _)| idx + 1);
    &key[..root.len() + end]
}

pub(super) async fn cmd_du(
    client: &AtlasClient,
    target: &str,
    depth: u8,
    top: u16,
    json: bool,
) -> Result<()> {
    let remote = RemotePath::parse(target)?;
    let prefix = normalize_prefix_dir(&remote.key);
    let mut total = Usage::default();
    let mut by_prefix = BTreeMap::<String, Usage>::new();
    let mut largest = BinaryHeap::new();
    scan(client, &remote.bucket, &prefix, true, None, |page| {
        for obj in page.objects {
            total.add(&obj)?;
            if depth > 0 {
                let group = group_prefix(&obj.key, &prefix, depth);
                by_prefix.entry(group.to_owned()).or_default().add(&obj)?;
            }
            if top > 0 {
                largest.push(Largest {
                    bytes: Reverse(obj.size as u64),
                    key: obj.key,
                    updated_at: obj.updated_at,
                });
                if largest.len() > top as usize {
                    largest.pop();
                }
            }
        }
        Ok(())
    })
    .await?;
    let mut groups: Vec<_> = by_prefix
        .into_iter()
        .map(|(prefix, usage)| Group { prefix, usage })
        .collect();
    // Stable sort preserves alphabetical order within equal sizes.
    groups.sort_by_key(|group| Reverse(group.usage.bytes));
    let report = Report {
        bucket: remote.bucket,
        prefix,
        total,
        groups,
        largest: largest.into_sorted_vec(),
    };
    if json {
        return crate::cmd::print_json(&report, false);
    }
    for group in report.groups {
        println!(
            "{:>12}  {:>8}  s3://{}/{}",
            format_bytes(group.usage.bytes),
            group.usage.objects,
            report.bucket,
            sanitize_for_tty(&group.prefix)
        );
    }
    println!(
        "{:>12}  {:>8}  total",
        format_bytes(report.total.bytes),
        report.total.objects
    );
    for obj in report.largest {
        println!(
            "{:>12}  {:>8}  s3://{}/{}",
            format_bytes(obj.bytes.0),
            "object",
            report.bucket,
            sanitize_for_tty(&obj.key)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disjoint_groups_at_each_depth() {
        let key = "data/夏/x/y/file";
        assert_eq!(group_prefix(key, "data/", 1), "data/夏/");
        assert_eq!(group_prefix(key, "data/", 2), "data/夏/x/");
        assert_eq!(group_prefix(key, "", 10), "data/夏/x/y/");
        assert_eq!(group_prefix("data/file", "data/", 1), "data/");
    }
}
