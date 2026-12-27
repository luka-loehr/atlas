//! atlas-share's admin API: what the Worker stores and serves.

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

use super::upload::with_retries;
use crate::App;

/// Files up to this size go up in one request; larger ones in parts. Small
/// parts keep the progress the app shows moving (R2's minimum is 5 MiB).
const SINGLE_MAX: u64 = 16 << 20;
const PART: usize = 16 << 20;

/// Hard software-enforced daily caps for Cloudflare R2 + Worker calls so even a
/// runaway retry loop can never exceed a $10/month ceiling across Class A ops
/// ($4.50/1M), Class B ops ($0.36/1M), storage ($0.015/GB-mo, 7-day expiry),
/// and Workers requests ($0.30/1M).
///
/// Worst-case 31-day saturation (ignoring free tiers):
/// - 25,000 Class A/day = 775k/mo  <= $3.49/mo ($0.00 inside 1M free tier)
/// - 200,000 Class B/day = 6.2M/mo <= $2.23/mo ($0.00 inside 10M free tier)
/// - 10 GiB/day * 7d = 70 GiB max  <= $1.05/mo ($0.90 after 10 GB free tier)
///
/// Total worst-case <= $6.77/mo (strictly below $10/mo hard cap).
const MAX_CLASS_A_PER_DAY: u64 = 25_000;
const MAX_CLASS_B_PER_DAY: u64 = 200_000;
const MAX_UPLOAD_BYTES_PER_DAY: u64 = 10 << 30;

#[derive(Clone, Copy)]
enum OpKind {
    ClassA,
    ClassB,
}

struct DailyBudget {
    day: u64,
    class_a: u64,
    class_b: u64,
    upload_bytes: u64,
}

impl DailyBudget {
    const fn new() -> Self {
        Self {
            day: 0,
            class_a: 0,
            class_b: 0,
            upload_bytes: 0,
        }
    }

    fn consume(&mut self, day: u64, kind: OpKind, bytes: u64) -> Result<()> {
        if self.day != day {
            self.day = day;
            self.class_a = 0;
            self.class_b = 0;
            self.upload_bytes = 0;
        }
        match kind {
            OpKind::ClassA => {
                if self.class_a >= MAX_CLASS_A_PER_DAY {
                    bail!(
                        "atlas-share daily Class A budget cap reached ({MAX_CLASS_A_PER_DAY}/day; $10/mo hard spend limit)"
                    );
                }
                if self.upload_bytes.saturating_add(bytes) > MAX_UPLOAD_BYTES_PER_DAY {
                    bail!(
                        "atlas-share daily upload byte cap reached ({} GiB/day; $10/mo hard spend limit)",
                        MAX_UPLOAD_BYTES_PER_DAY >> 30
                    );
                }
                self.class_a += 1;
                self.upload_bytes = self.upload_bytes.saturating_add(bytes);
            }
            OpKind::ClassB => {
                if self.class_b >= MAX_CLASS_B_PER_DAY {
                    bail!(
                        "atlas-share daily Class B budget cap reached ({MAX_CLASS_B_PER_DAY}/day; $10/mo hard spend limit)"
                    );
                }
                self.class_b += 1;
            }
        }
        Ok(())
    }
}

static SHARE_BUDGET: Mutex<DailyBudget> = Mutex::new(DailyBudget::new());

fn utc_day() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 86_400
}

fn check_budget(kind: OpKind, bytes: u64) -> Result<()> {
    SHARE_BUDGET
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .consume(utc_day(), kind, bytes)
}

pub(super) struct Remote {
    http: reqwest::Client,
    base: String,
    token: String,
}

impl Remote {
    pub(super) fn new(app: &App) -> Option<Self> {
        Some(Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(600))
                .build()
                .ok()?,
            base: app.cfg.share_url.clone()?,
            token: app.cfg.share_token.clone()?,
        })
    }

    fn file_url(&self, id: &str, kind: &str, asset: &str) -> String {
        format!("{}/api/shares/{id}/files/{kind}/{asset}", self.base)
    }

    async fn send(
        &self,
        kind: OpKind,
        bytes: u64,
        req: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response> {
        check_budget(kind, bytes)?;
        let res = req.bearer_auth(&self.token).send().await?;
        if !res.status().is_success() {
            let status = res.status();
            let body = res.text().await.unwrap_or_default();
            return Err(anyhow!(
                "atlas-share answered {status}: {}",
                body.chars().take(200).collect::<String>()
            ));
        }
        Ok(res)
    }

    /// Stores one file, skipping one already there at the same size.
    /// `sent` hears the bytes of every part as it lands.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn put_file(
        &self,
        id: &str,
        kind: &str,
        asset: &str,
        path: &Path,
        mime: &str,
        size: u64,
        sent: &(dyn Fn(u64) + Sync),
    ) -> Result<()> {
        let url = self.file_url(id, kind, asset);
        check_budget(OpKind::ClassB, 0)?;
        let head = self.http.head(&url).bearer_auth(&self.token).send().await?;
        // HEAD has an empty body. Its Content-Length header describes the
        // stored file, while reqwest's content_length() measures the body.
        let stored_bytes = head
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse::<u64>().ok());
        if head.status().is_success() && stored_bytes == Some(size) {
            return Ok(());
        }
        if size <= SINGLE_MAX {
            let body = tokio::fs::read(path).await?;
            self.send(
                OpKind::ClassA,
                body.len() as u64,
                self.http.put(&url).header("content-type", mime).body(body),
            )
            .await?;
            return Ok(());
        }
        #[derive(Deserialize)]
        struct Started {
            upload_id: String,
        }
        #[derive(Deserialize)]
        struct Part {
            etag: String,
        }
        let started: Started = self
            .send(
                OpKind::ClassA,
                0,
                self.http
                    .post(format!("{url}?uploads"))
                    .header("content-type", mime),
            )
            .await?
            .json()
            .await?;
        let mut file = tokio::fs::File::open(path).await?;
        let mut parts = Vec::new();
        let mut buf = vec![0u8; PART];
        for n in 1.. {
            let read = read_full(&mut file, &mut buf).await?;
            if read == 0 {
                break;
            }
            let chunk = buf[..read].to_vec();
            let part_url = format!("{url}?upload_id={}&part={n}", started.upload_id);
            let part: Part = with_retries(|| async {
                Ok(self
                    .send(
                        OpKind::ClassA,
                        chunk.len() as u64,
                        self.http.put(&part_url).body(chunk.clone()),
                    )
                    .await?
                    .json()
                    .await?)
            })
            .await?;
            parts.push(json!({ "part": n, "etag": part.etag }));
            sent(read as u64);
            if read < PART {
                break;
            }
        }
        self.send(
            OpKind::ClassA,
            0,
            self.http
                .post(format!("{url}?upload_id={}&complete", started.upload_id))
                .json(&json!({ "parts": parts })),
        )
        .await?;
        Ok(())
    }

    /// Stores the link preview; false when this atlas-share predates them
    /// (the page then shows the first thumbnail, as before).
    pub(super) async fn preview(&self, id: &str, jpeg: &[u8]) -> Result<bool> {
        let url = format!("{}/api/shares/{id}/og", self.base);
        let req = self
            .http
            .put(&url)
            .header("content-type", "image/jpeg")
            .body(jpeg.to_vec());
        match self.send(OpKind::ClassA, jpeg.len() as u64, req).await {
            Ok(_) => Ok(true),
            Err(e) if e.to_string().starts_with("atlas-share answered 404") => {
                tracing::warn!(
                    "share {id}: atlas-share has no link previews yet; `atlas share setup` updates it"
                );
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    pub(super) async fn progress(&self, id: &str, body: &Value) -> Result<()> {
        self.send(
            OpKind::ClassA,
            0,
            self.http
                .put(format!("{}/api/shares/{id}/progress", self.base))
                .json(body),
        )
        .await?;
        Ok(())
    }

    /// Every share id atlas-share holds files for.
    pub(super) async fn ids(&self) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Ids {
            ids: Vec<String>,
        }
        Ok(self
            .send(
                OpKind::ClassA,
                0,
                self.http.get(format!("{}/api/shares", self.base)),
            )
            .await?
            .json::<Ids>()
            .await?
            .ids)
    }

    pub(super) async fn manifest(&self, id: &str, manifest: &Value) -> Result<()> {
        self.send(
            OpKind::ClassA,
            0,
            self.http
                .put(format!("{}/api/shares/{id}", self.base))
                .json(manifest),
        )
        .await?;
        Ok(())
    }

    pub(super) async fn delete(&self, id: &str) -> Result<()> {
        self.send(
            OpKind::ClassA,
            0,
            self.http.delete(format!("{}/api/shares/{id}", self.base)),
        )
        .await?;
        Ok(())
    }
}

/// Fills `buf` unless the file ends first; returns the bytes read.
async fn read_full(file: &mut tokio::fs::File, buf: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..]).await?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn resume_uses_remote_size_even_with_an_empty_head_body() {
        use axum::{Router, routing::get};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let puts = Arc::new(AtomicUsize::new(0));
        let counter = puts.clone();
        let app = Router::new().route(
            "/api/shares/sample/files/t/item",
            get(|| async { "already here" }).put(move || async move {
                counter.fetch_add(1, Ordering::Relaxed);
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let remote = Remote {
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            base: format!("http://{}", listener.local_addr().unwrap()),
            token: "test".into(),
        };
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let path = std::env::temp_dir().join(crate::util::temp_name("share-resume"));
        for (contents, expected_puts) in [("already here", 0), ("changed", 1), ("", 2)] {
            tokio::fs::write(&path, contents).await.unwrap();
            remote
                .put_file(
                    "sample",
                    "t",
                    "item",
                    &path,
                    "text/plain",
                    contents.len() as u64,
                    &|_| {},
                )
                .await
                .unwrap();
            tokio::fs::remove_file(&path).await.unwrap();
            assert_eq!(puts.load(Ordering::Relaxed), expected_puts);
        }
        server.abort();
    }

    #[test]
    fn daily_budget_caps_class_a_class_b_and_bytes_and_resets_next_day() {
        let mut b = DailyBudget::new();
        for _ in 0..MAX_CLASS_A_PER_DAY {
            b.consume(100, OpKind::ClassA, 0).unwrap();
        }
        assert!(b.consume(100, OpKind::ClassA, 0).is_err());

        for _ in 0..MAX_CLASS_B_PER_DAY {
            b.consume(100, OpKind::ClassB, 0).unwrap();
        }
        assert!(b.consume(100, OpKind::ClassB, 0).is_err());

        // New UTC day resets counters cleanly.
        b.consume(101, OpKind::ClassA, MAX_UPLOAD_BYTES_PER_DAY)
            .unwrap();
        assert!(b.consume(101, OpKind::ClassA, 1).is_err());
    }
}
