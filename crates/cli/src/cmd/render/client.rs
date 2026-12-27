use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::cmd::download::{self, Expect};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Method, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::fs;

use super::archive;
use crate::client::check_response;
use crate::cmd::transport::{Service, Transport};

pub(super) struct Render(Transport);

#[derive(Deserialize)]
struct Output {
    path: String,
    bytes: u64,
    sha256: String,
}

fn safe_path(s: &str) -> Result<()> {
    ensure!(
        !s.contains('\\')
            && !s.chars().any(char::is_control)
            && s.split('/').all(|c| !matches!(c, "" | "." | "..")),
        "invalid render output path"
    );
    Ok(())
}

impl Render {
    pub async fn load() -> Result<Self> {
        Ok(Self(Transport::connect(Service::Render).await?))
    }

    async fn get(&self, parts: &[&str]) -> Result<Response> {
        let r = self
            .0
            .request(Method::GET, parts)?
            .timeout(Duration::from_secs(60))
            .send()
            .await?;
        check_response(r).await
    }

    pub async fn info(&self) -> Result<Value> {
        Ok(self.get(&[]).await?.json().await?)
    }
    pub async fn list(&self) -> Result<Value> {
        Ok(self.get(&["jobs"]).await?.json().await?)
    }
    pub async fn status(&self, id: &str) -> Result<Value> {
        Ok(self.get(&["jobs", id]).await?.json().await?)
    }
    pub async fn logs(&self, id: &str) -> Result<String> {
        Ok(self.get(&["jobs", id, "logs"]).await?.text().await?)
    }
    pub async fn cancel(&self, id: &str) -> Result<Value> {
        let r = self
            .0
            .request(Method::POST, &["jobs", id, "cancel"])?
            .send()
            .await?;
        Ok(check_response(r).await?.json().await?)
    }
    pub async fn purge(&self, id: &str) -> Result<Value> {
        let r = self
            .0
            .request(Method::DELETE, &["jobs", id])?
            .send()
            .await?;
        let r = check_response(r).await?;
        if r.status() == reqwest::StatusCode::NO_CONTENT {
            return Ok(json!({"purged":id}));
        }
        Ok(r.json().await?)
    }
    pub async fn submit(&self, project: &Path, job: &Value, key: Option<&str>) -> Result<Value> {
        let mut request = self
            .0
            .request(Method::POST, &["jobs"])?
            .header("Content-Type", "application/x-tar")
            .header("X-Atlas-Job", STANDARD.encode(serde_json::to_vec(job)?));
        if let Some(key) = key {
            request = request.header("Idempotency-Key", key);
        }
        let r = request.body(archive::upload(project).await?).send().await?;
        Ok(check_response(r).await?.json().await?)
    }

    pub async fn fetch(
        &self,
        id: &str,
        file: Option<&str>,
        all: bool,
        partial: bool,
        out: Option<PathBuf>,
    ) -> Result<Value> {
        let job = self.status(id).await?;
        match job["status"].as_str() {
            Some("succeeded") => {}
            Some("failed" | "cancelled") => ensure!(
                partial,
                "job {id} did not succeed. To recover available files, pass --partial"
            ),
            _ => bail!("job {id} is not finished"),
        }
        let outputs: Vec<Output> =
            serde_json::from_value(job["outputs"].clone()).context("missing outputs")?;
        ensure!(!outputs.is_empty(), "job has no output files");
        for o in &outputs {
            safe_path(&o.path)?;
        }
        let mut saved = vec![];
        if all {
            let dir = out.unwrap_or_else(|| PathBuf::from(format!("render-{id}")));
            // The sum of valid u64 file sizes can exceed u64. Check the
            // complete manifest before creating a tree or fetching a byte.
            let total = outputs.iter().map(|o| u128::from(o.bytes)).sum();
            download::check_space(&dir, total, true)?;
            fs::create_dir(&dir).await.with_context(|| {
                format!(
                    "choose a new output directory, failed to create {}",
                    dir.display()
                )
            })?;
            for o in &outputs {
                saved.push(self.download(id, o, &dir.join(&o.path)).await?);
            }
        } else {
            let o = match file {
                Some(path) => outputs
                    .iter()
                    .find(|o| o.path == path)
                    .context("file missing from output manifest")?,
                None if outputs.len() == 1 => &outputs[0],
                None => bail!("multiple outputs, pass a relative file path or --all"),
            };
            let name = Path::new(&o.path).file_name().context("missing filename")?;
            let dest = out.unwrap_or_else(|| PathBuf::from(name));
            download::check_space(&dest, u128::from(o.bytes), false)?;
            saved.push(self.download(id, o, &dest).await?);
        }
        Ok(json!({"files":saved}))
    }

    async fn download(&self, id: &str, o: &Output, dest: &Path) -> Result<Value> {
        let mut parts = vec!["jobs", id, "files"];
        parts.extend(o.path.split('/'));
        download::save(
            self.0.request(Method::GET, &parts)?,
            dest,
            Expect::Artifact {
                bytes: o.bytes,
                sha256: &o.sha256,
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_relative_paths() {
        for bad in ["", "../out", "a//b", "x/./z", "a/..", "/a", "a\\b", "a\nb"] {
            assert!(safe_path(bad).is_err());
        }
        assert!(safe_path("scene one/preview #2.png").is_ok());
    }
}
