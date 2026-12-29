use crate::{
    GIB, Shared,
    model::{self, Job, MAX_UPLOAD, Queue},
};
use axum::{
    Extension, Json,
    body::Body,
    extract::{ConnectInfo, Path, Request, State},
    http::{HeaderMap, StatusCode as Code, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{net::SocketAddr, path::PathBuf, time::Duration};
use subtle::ConstantTimeEq;
use tokio::{
    fs::{self, File},
    io::AsyncWriteExt,
};
use tokio_util::io::ReaderStream;

pub struct Error(Code, String);
type Result<T> = std::result::Result<T, Error>;
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        eprintln!("storage: {e}");
        Error(
            Code::INTERNAL_SERVER_ERROR,
            "storage operation failed".into(),
        )
    }
}
fn invalid(m: &str) -> Error {
    Error(Code::BAD_REQUEST, m.into())
}
fn missing() -> Error {
    Error(Code::NOT_FOUND, "unknown job or file".into())
}
fn busy(m: &str) -> Error {
    Error(Code::TOO_MANY_REQUESTS, m.into())
}
fn hash(data: impl AsRef<[u8]>) -> String {
    model::hex(&Sha256::digest(data))
}
fn store_error(e: anyhow::Error) -> Error {
    eprintln!("state: {e}");
    Error(Code::INTERNAL_SERVER_ERROR, "cannot persist job".into())
}

pub async fn auth(
    State(s): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    mut req: Request,
    next: Next,
) -> Response {
    let value = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|v| v.len() >= 32 && v.len() <= 256);
    if let Some(key) = value {
        let h = hash(key);
        if let Some(c) = s
            .config
            .clients
            .iter()
            .find(|c| addr.ip() == c.ip && bool::from(c.sha256.as_bytes().ct_eq(h.as_bytes())))
        {
            req.extensions_mut().insert(c.owner.clone());
            let mut res = next.run(req).await;
            res.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            return res;
        }
    }
    (Code::UNAUTHORIZED, "render authorization required").into_response()
}
pub async fn info(State(s): State<Shared>, Extension(owner): Extension<String>) -> Json<Value> {
    let gpu = s.metrics.lock().await.clone();
    let queue = s.queue.lock().await;
    let client = s.config.client(&owner).expect("authenticated owner");
    let mut res = json!({
        "version":env!("CARGO_PKG_VERSION"),"owner":owner,
        "libraries":client.libraries.keys().collect::<Vec<_>>(),
        "gpu":gpu,"kinds":model::KINDS,
        "running":queue.values().filter(|j|matches!(j.status.as_str(),"running"|"cancelling")).count(),
        "queued":queue.values().filter(|j|j.status=="queued").count(),
        "max_upload_bytes":MAX_UPLOAD,
        "available_bytes":model::free_space(&s.config.root).ok(),
        "parallel":s.config.parallel,
        "vram_budget_mib":s.capacity,
        "ml_lease":s.config.root.join("ml.lease").exists()
    });
    if client.monitor {
        let mut jobs: Vec<_> = queue.values().collect();
        jobs.sort_by_key(|j| {
            (
                j.terminal(),
                std::cmp::Reverse(j.finished_at.unwrap_or(j.created_at)),
            )
        });
        res["activity"]=Value::Array(jobs.iter().take_while(|j|!j.terminal()).chain(
            jobs.iter().filter(|j|j.terminal()).take(10)
        ).map(|j|json!({
            "id":j.id,"owner":j.owner,"kind":j.kind,"status":j.status,
            "created_at":j.created_at,"started_at":j.started_at,"finished_at":j.finished_at,
            "workers":j.workers,"progress":j.progress,"vram_mib":j.vram_mib,
            "structured_progress":j.structured_progress,"progress_updated_at":j.progress_updated_at,
            "file_count":j.outputs.len()
        })).collect());
    }
    Json(res)
}
fn mine<'a>(q: &'a Queue, owner: &str, id: &str) -> Result<&'a Job> {
    q.get(id).filter(|j| j.owner == owner).ok_or_else(missing)
}
pub async fn list(
    State(s): State<Shared>,
    Extension(owner): Extension<String>,
) -> Json<Vec<Value>> {
    let q = s.queue.lock().await;
    let mut jobs: Vec<_> = q.values().filter(|j| j.owner == owner).collect();
    jobs.sort_by_key(|j| std::cmp::Reverse(j.created_at));
    let admission = s.admission.lock().await;
    let state = admission.snapshot(&q, s.config.parallel, s.capacity);
    Json(
        jobs.into_iter()
            .map(|j| state.annotate(j, j.summary()))
            .collect(),
    )
}
pub async fn status(
    State(s): State<Shared>,
    Extension(owner): Extension<String>,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    let q = s.queue.lock().await;
    let j = mine(&q, &owner, &id)?;
    let admission = s.admission.lock().await;
    let state = admission.snapshot(&q, s.config.parallel, s.capacity);
    Ok(Json(state.annotate(j, j.public())))
}
pub async fn cancel(
    State(s): State<Shared>,
    Extension(owner): Extension<String>,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    let mut q = s.queue.lock().await;
    let mut j = mine(&q, &owner, &id)?.clone();
    if !j.terminal() {
        if j.status == "queued" {
            j.status = "cancelled".into();
            j.finished_at = Some(model::now())
        } else {
            j.status = "cancelling".into()
        }
        j.save(&s.config.root).map_err(store_error)?;
        q.insert(id, j.clone());
        s.wake.notify_one();
    }
    Ok(Json(j.public()))
}
pub async fn purge(
    State(s): State<Shared>,
    Extension(owner): Extension<String>,
    Path(id): Path<String>,
) -> Result<Code> {
    let dir;
    {
        let mut q = s.queue.lock().await;
        let j = mine(&q, &owner, &id)?;
        if !j.terminal()
            || q.values()
                .any(|r| !r.terminal() && r.resume_from.as_ref() == Some(&id))
        {
            return Err(Error(Code::CONFLICT, "job is still in use".into()));
        }
        dir = s.config.root.join(format!(".purge-{id}-{}", j.uid));
        std::fs::rename(j.dir(&s.config.root), &dir)?;
        q.remove(&id);
    }
    let state = s.clone();
    tokio::spawn(async move { crate::worker::discard(&state, &dir).await })
        .await
        .map_err(std::io::Error::other)?
        .map_err(|e| {
            eprintln!("purge: {e}");
            Error(
                Code::INTERNAL_SERVER_ERROR,
                "purge incomplete, will retry at startup".into(),
            )
        })?;
    Ok(Code::NO_CONTENT)
}

struct Staging(PathBuf);
impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub async fn submit(
    State(s): State<Shared>,
    Extension(owner): Extension<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<(Code, Json<Value>)> {
    let _guard = s
        .uploads
        .clone()
        .try_acquire_owned()
        .map_err(|_| busy("upload slots busy"))?;
    let h = headers
        .get("x-atlas-job")
        .ok_or_else(|| invalid("missing X-Atlas-Job"))?;
    if h.len() > 16384 {
        return Err(invalid("manifest too large"));
    }
    let raw = STANDARD
        .decode(h.as_bytes())
        .map_err(|_| invalid("expected standard base64"))?;
    let manifest: Value = serde_json::from_slice(&raw).map_err(|_| invalid("invalid job JSON"))?;
    let key = headers.get("idempotency-key").map(|v| hash(v.as_bytes()));
    let id = format!("{:032x}", rand::random::<u128>());
    let mut j = Job::create(id.clone(), owner.clone(), &manifest, key, s.capacity)
        .map_err(|e| invalid(&e.to_string()))?;
    j.uid = s.config.client(&owner).ok_or_else(missing)?.uid;
    let root = &s.config.root;
    let stage = Staging(root.join(format!(".upload-{id}")));
    fs::create_dir(&stage.0).await?;
    let input = stage.0.join("input");
    fs::create_dir(&input).await?;
    let mut tar = File::create(input.join("project.tar")).await?;
    let mut stream = body.into_data_stream();
    let mut digest = Sha256::new();
    let mut check = 0;
    while let Some(part) = tokio::time::timeout(Duration::from_secs(90), stream.next())
        .await
        .map_err(|_| Error(Code::REQUEST_TIMEOUT, "idle upload".into()))?
    {
        let part = part.map_err(|_| invalid("incomplete upload"))?;
        j.input_bytes += part.len() as u64;
        if j.input_bytes > MAX_UPLOAD {
            return Err(Error(
                Code::PAYLOAD_TOO_LARGE,
                "archive exceeds limit".into(),
            ));
        }
        if j.input_bytes >= check {
            if model::free_space(root)? < 4 * GIB {
                return Err(Error(
                    Code::INSUFFICIENT_STORAGE,
                    "spool reserve reached".into(),
                ));
            }
            check = j.input_bytes + 16 * 1024 * 1024;
        }
        digest.update(&part);
        tar.write_all(&part).await?;
    }
    if j.input_bytes == 0 {
        return Err(invalid("empty project archive"));
    }
    tar.sync_all().await?;
    j.input_sha256 = model::hex(&digest.finalize());
    j.request_hash = hash(format!("{}{}", manifest, j.input_sha256));
    fs::write(input.join("job.json"), &raw).await?;
    File::open(input.join("job.json")).await?.sync_all().await?;
    fs::create_dir(stage.0.join("work")).await?;
    fs::write(stage.0.join("log"), []).await?;
    let mut q = s.queue.lock().await;
    if let Some(k) = &j.key_hash
        && let Some(prev) = q
            .values()
            .find(|p| p.owner == owner && p.key_hash.as_ref() == Some(k))
    {
        if prev.request_hash != j.request_hash {
            return Err(Error(
                Code::CONFLICT,
                "idempotency key already used with different content".into(),
            ));
        }
        return Ok((Code::OK, Json(prev.public())));
    }
    if let Some(parent) = &j.resume_from {
        let p = mine(&q, &owner, parent)?;
        if !p.terminal() || p.outputs.is_empty() {
            return Err(invalid("resume source must be finished and have outputs"));
        }
    }
    if q.values()
        .filter(|p| p.owner == owner && !p.terminal())
        .count()
        >= 24
    {
        return Err(busy("client queue full"));
    }
    std::fs::File::open(&input)?.sync_all()?;
    j.save_in(&stage.0).map_err(store_error)?;
    std::fs::rename(&stage.0, j.dir(root))?;
    std::fs::File::open(root)?.sync_all()?;
    q.insert(id, j.clone());
    s.wake.notify_one();
    Ok((Code::ACCEPTED, Json(j.public())))
}

async fn send(file: File, content_type: &str) -> Result<Response> {
    let len = file.metadata().await?.len();
    Ok((
        [
            (header::CONTENT_TYPE, content_type.to_owned()),
            (header::CONTENT_LENGTH, len.to_string()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
        ],
        Body::from_stream(ReaderStream::new(file.take(len))),
    )
        .into_response())
}
use tokio::io::AsyncReadExt;
pub async fn logs(
    State(s): State<Shared>,
    Extension(owner): Extension<String>,
    Path(id): Path<String>,
) -> Result<Response> {
    let dir = {
        let q = s.queue.lock().await;
        mine(&q, &owner, &id)?.dir(&s.config.root)
    };
    send(
        File::open(dir.join("log")).await.map_err(|_| missing())?,
        "text/plain; charset=utf-8",
    )
    .await
}
pub async fn download(
    State(s): State<Shared>,
    Extension(owner): Extension<String>,
    Path((id, path)): Path<(String, String)>,
) -> Result<Response> {
    let p = {
        let q = s.queue.lock().await;
        let j = mine(&q, &owner, &id)?;
        if !j.terminal() || !model::relative(&path) || !j.outputs.iter().any(|a| a.path == path) {
            return Err(missing());
        }
        j.dir(&s.config.root).join("work/output").join(&path)
    };
    send(
        File::open(p).await.map_err(|_| missing())?,
        "application/octet-stream",
    )
    .await
}

#[cfg(test)]
mod feedback_tests {
    use super::*;
    use crate::{App, progress};
    use std::sync::Arc;
    use tokio::sync::{Mutex, Notify, Semaphore};

    #[tokio::test]
    async fn list_and_detail_follow_a_custom_job() {
        let id = "0".repeat(32);
        let mut job = Job::create(
            id.clone(),
            "owner".into(),
            &json!({"kind":"shell","entry":"run.sh"}),
            None,
            8192,
        )
        .unwrap();
        let other = Job::create(
            "1".repeat(32),
            "other".into(),
            &json!({"kind":"shell","entry":"run.sh"}),
            None,
            8192,
        )
        .unwrap();
        let s = Arc::new(App {
            config: serde_json::from_value(
                json!({"listen":"127.0.0.1:8790","image":"test","root":"/unused","clients":[]}),
            )
            .unwrap(),
            queue: Mutex::new(Queue::from([
                (id.clone(), job.clone()),
                (other.id.clone(), other),
            ])),
            wake: Notify::new(),
            uploads: Arc::new(Semaphore::new(1)),
            capacity: 8192,
            metrics: Mutex::new(json!({})),
            admission: Mutex::default(),
        });
        let owner = || Extension("owner".to_string());
        let Json(items) = list(State(s.clone()), owner()).await;
        assert_eq!(items.len(), 1);
        assert!(items[0]["queue_position"].is_number());
        assert_eq!(items[0]["admission_wait_reason"], "scheduler_starting");
        job.status = "running".into();
        progress::apply(&mut job,br#"ATLAS_PROGRESS {"phase":"render","first":601,"last":1200,"completed":143,"total":600,"last_verified_frame":743,"elapsed_s":303,"seq":17}"#,123);
        s.queue.lock().await.insert(id.clone(), job);
        let Json(items) = list(State(s.clone()), owner()).await;
        let Json(detail) = status(State(s), owner(), Path(id)).await.ok().unwrap();
        for v in [&items[0], &detail] {
            assert!(v["queue_position"].is_null());
            assert!(v["admission_wait_reason"].is_null());
            assert_eq!(v["progress"], "render 143/600");
            assert_eq!(v["structured_progress"]["last_verified_frame"], 743);
            assert_eq!(v["progress_updated_at"], 123);
        }
    }
}
