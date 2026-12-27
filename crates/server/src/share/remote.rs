//! atlas-share's admin API: what the Worker stores and serves.

use std::fs::{self, File};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

use super::upload::with_retries;
use crate::App;

/// Files up to this size go up in one request; larger ones in parts. Small
/// parts keep the progress the app shows moving (R2's minimum is 5 MiB).
const SINGLE_MAX: u64 = 16 << 20;
const PART: usize = 16 << 20;

// Atlas admin requests per UTC day. Public traffic and R2 fan-out are
// independent, so these limits cannot guarantee an account spending ceiling.
const MAX_CLASS_A_PER_DAY: u64 = 25_000;
const MAX_CLASS_B_PER_DAY: u64 = 200_000;
const MAX_UPLOAD_BYTES_PER_DAY: u64 = 10 << 30;

#[derive(Clone, Copy)]
enum OpKind {
    ClassA,
    ClassB,
}

#[derive(Deserialize, serde::Serialize)]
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
        if self.day > day {
            bail!("share budget clock moved backwards");
        }
        if self.day < day {
            self.day = day;
            self.class_a = 0;
            self.class_b = 0;
            self.upload_bytes = 0;
        }
        match kind {
            OpKind::ClassA => {
                if self.class_a >= MAX_CLASS_A_PER_DAY {
                    bail!(
                        "atlas-share daily Class A budget cap reached ({MAX_CLASS_A_PER_DAY}/day)"
                    );
                }
                if self.upload_bytes.saturating_add(bytes) > MAX_UPLOAD_BYTES_PER_DAY {
                    bail!(
                        "atlas-share daily upload byte cap reached ({} GiB/day)",
                        MAX_UPLOAD_BYTES_PER_DAY >> 30
                    );
                }
                self.class_a += 1;
                self.upload_bytes = self.upload_bytes.saturating_add(bytes);
            }
            OpKind::ClassB => {
                if self.class_b >= MAX_CLASS_B_PER_DAY {
                    bail!(
                        "atlas-share daily Class B budget cap reached ({MAX_CLASS_B_PER_DAY}/day)"
                    );
                }
                self.class_b += 1;
            }
        }
        Ok(())
    }
}

// The lock inode stays put while the ledger is atomically replaced. Reserve
// before sending, including failed attempts. A damaged ledger fails closed.
fn reserve(root: &Path, day: u64, kind: OpKind, bytes: u64) -> Result<()> {
    let lock = File::options()
        .create(true)
        .append(true)
        .open(root.join(".share-budget.lock"))?;
    lock.lock()?;
    let path = root.join(".share-budget.json");
    let mut budget: DailyBudget = match fs::read(&path) {
        Ok(data) => serde_json::from_slice(&data)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => DailyBudget::new(),
        Err(e) => return Err(e.into()),
    };
    budget.consume(day, kind, bytes)?;
    let tmp = root.join(".share-budget.tmp");
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    serde_json::to_writer(&file, &budget)?;
    file.sync_all()?;
    fs::rename(tmp, path)?;
    File::open(root)?.sync_all()?;
    Ok(())
}

#[derive(Debug)]
pub(super) struct StopRetry;

impl std::fmt::Display for StopRetry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("share request stopped")
    }
}

fn status_error(status: reqwest::StatusCode, body: &str) -> anyhow::Error {
    let e = anyhow!(
        "atlas-share answered {status}: {}",
        body.chars().take(200).collect::<String>()
    );
    if status.is_server_error() || status == reqwest::StatusCode::REQUEST_TIMEOUT {
        e
    } else {
        e.context(StopRetry)
    }
}

fn utc_day() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 86_400
}

pub(super) struct Remote {
    root: PathBuf,
    http: reqwest::Client,
    base: String,
    token: String,
}

impl Remote {
    pub(super) fn new(app: &App) -> Option<Self> {
        Some(Self {
            root: app.cfg.photos_dir.clone(),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .timeout(Duration::from_secs(600))
                .build()
                .ok()?,
            base: app.cfg.share_url.clone()?,
            token: app.cfg.share_token.clone()?,
        })
    }

    async fn check_budget(&self, kind: OpKind, bytes: u64) -> Result<()> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || reserve(&root, utc_day(), kind, bytes))
            .await?
            .context(StopRetry)
    }

    fn file_url(&self, id: &str, kind: &str, asset: &str) -> String {
        format!("{}/api/shares/{id}/files/{kind}/{asset}", self.base)
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let req = req.bearer_auth(&self.token).build()?;
        let actual = match req.body() {
            None => 0,
            Some(body) => body.as_bytes().context("unknown share upload size")?.len() as u64,
        };
        self.check_budget(OpKind::ClassA, actual).await?;
        let res = self.http.execute(req).await?;
        if !res.status().is_success() {
            let status = res.status();
            let body = res.text().await.unwrap_or_default();
            return Err(status_error(status, &body));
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
        self.check_budget(OpKind::ClassB, 0).await?;
        let head = self.http.head(&url).bearer_auth(&self.token).send().await?;
        // HEAD has no body. Read the stored size from the header, not the body hint.
        if head.status() != reqwest::StatusCode::NOT_FOUND {
            if !head.status().is_success() {
                return Err(status_error(head.status(), "file size check"));
            }
            let stored: u64 = head
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .context("missing share file length")?
                .to_str()?
                .parse()?;
            if stored == size {
                return Ok(());
            }
        }
        if size <= SINGLE_MAX {
            let body = tokio::fs::read(path).await?;
            self.send(self.http.put(&url).header("content-type", mime).body(body))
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
                    .send(self.http.put(&part_url).body(chunk.clone()))
                    .await?
                    .json()
                    .await?)
            })
            .await
            .context(StopRetry)?;
            parts.push(json!({ "part": n, "etag": part.etag }));
            sent(read as u64);
            if read < PART {
                break;
            }
        }
        self.send(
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
        match self.send(req).await {
            Ok(_) => Ok(true),
            Err(e)
                if e.chain()
                    .any(|cause| cause.to_string().starts_with("atlas-share answered 404")) =>
            {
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
            .send(self.http.get(format!("{}/api/shares", self.base)))
            .await?
            .json::<Ids>()
            .await?
            .ids)
    }

    pub(super) async fn manifest(&self, id: &str, manifest: &Value) -> Result<()> {
        self.send(
            self.http
                .put(format!("{}/api/shares/{id}", self.base))
                .json(manifest),
        )
        .await?;
        Ok(())
    }

    pub(super) async fn delete(&self, id: &str) -> Result<()> {
        self.send(self.http.delete(format!("{}/api/shares/{id}", self.base)))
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
        let root = std::env::temp_dir().join(super::super::new_id().unwrap());
        fs::create_dir(&root).unwrap();
        let remote = Remote {
            root: root.clone(),
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            base: format!("http://{}", listener.local_addr().unwrap()),
            token: "test".into(),
        };
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let path = root.join("share-resume");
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
        fs::remove_dir_all(root).unwrap();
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

    #[test]
    fn budget_survives_process_restart() {
        const CHILD: &str = "ATLAS_TEST_SHARE_BUDGET_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let root = Path::new(".");
            reserve(root, 42, OpKind::ClassB, 0).unwrap();
            reserve(root, 42, OpKind::ClassA, 1).unwrap();
            assert!(reserve(root, 42, OpKind::ClassA, 1).is_err());
            return;
        }

        let dir = std::env::temp_dir().join(super::super::new_id().unwrap());
        fs::create_dir(&dir).unwrap();
        reserve(&dir, 42, OpKind::ClassA, MAX_UPLOAD_BYTES_PER_DAY - 1).unwrap();
        reserve(&dir, 42, OpKind::ClassB, 0).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "share::remote::tests::budget_survives_process_restart",
            ])
            .current_dir(&dir)
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        let data = fs::read(dir.join(".share-budget.json")).unwrap();
        let saved: DailyBudget = serde_json::from_slice(&data).unwrap();
        assert_eq!((saved.day, saved.class_a, saved.class_b), (42, 2, 2));
        assert_eq!(saved.upload_bytes, MAX_UPLOAD_BYTES_PER_DAY);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reservations_survive_reopen_and_competing_writers() {
        let dir = std::env::temp_dir().join(super::super::new_id().unwrap());
        fs::create_dir(&dir).unwrap();
        let results = std::thread::scope(|scope| {
            let jobs: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| reserve(&dir, 42, OpKind::ClassA, MAX_UPLOAD_BYTES_PER_DAY / 4))
                })
                .collect();
            jobs.into_iter()
                .map(|j| j.join().unwrap())
                .filter(Result::is_ok)
                .count()
        });
        assert_eq!(results, 4);
        assert!(reserve(&dir, 42, OpKind::ClassA, 1).is_err());
        assert!(reserve(&dir, 41, OpKind::ClassA, 1).is_err());
        reserve(&dir, 43, OpKind::ClassA, 1).unwrap();
        fs::write(dir.join(".share-budget.json"), b"broken").unwrap();
        assert!(reserve(&dir, 43, OpKind::ClassA, 1).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn denied_requests_do_not_retry_or_write() {
        use axum::{
            Router,
            http::{Method, StatusCode},
            routing::any,
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let router = Router::new().fallback(any(move |method: Method| {
            let count = count.clone();
            async move {
                assert_eq!(method, Method::HEAD);
                match count.fetch_add(1, Ordering::Relaxed) {
                    0 => (StatusCode::TOO_MANY_REQUESTS, [("content-length", "0")]),
                    _ => (StatusCode::OK, [("content-length", "37")]),
                }
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let root = std::env::temp_dir().join(super::super::new_id().unwrap());
        fs::create_dir(&root).unwrap();
        let remote = Remote {
            root: root.clone(),
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            base,
            token: "local-test".into(),
        };
        let send = || {
            remote.put_file(
                "id",
                "t",
                "a",
                Path::new("absent"),
                "image/jpeg",
                37,
                &|_| {},
            )
        };
        assert!(with_retries(send).await.unwrap_err().is::<StopRetry>());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        send().await.unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        server.abort();
        fs::remove_dir_all(root).unwrap();
    }
}
