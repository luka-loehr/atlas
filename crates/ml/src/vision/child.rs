//! Isolated child process for the vision stage.
//!
//! ONNX Runtime's CUDA execution provider and glibc's allocator retain ~1.5 GB
//! of host memory per session load/drop cycle when sessions are recreated inside
//! a long-lived process. Running the vision engines in an on-demand
//! `atlas-ml vision-worker` child process (just like `llama-server` for the
//! embedder) guarantees that the OS reclaims 100% of host RAM, swap, and GPU
//! VRAM every time the worker unloads on idle, and isolates native ONNX/CUDA
//! crashes from the main daemon.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Semaphore, mpsc, oneshot};

use crate::Worker;
use crate::jobs::Outcome;

const START_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Serialize, Deserialize)]
struct Request {
    seq: u64,
    id: String,
}

#[derive(Serialize, Deserialize)]
struct Response {
    seq: u64,
    outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Outcome>>>>>;

struct ActiveChild {
    child: Child,
    tx: mpsc::UnboundedSender<Request>,
    pending: Pending,
}

/// Manages the on-demand `atlas-ml vision-worker` child process.
#[derive(Default)]
pub struct Runner {
    state: Mutex<Option<ActiveChild>>,
    next_seq: AtomicU64,
}

impl Runner {
    pub async fn run(&self, id: &str) -> Result<Outcome> {
        let (seq, tx, rx) = {
            let mut guard = self.state.lock().await;
            let needs_spawn = match guard.as_mut() {
                Some(active) => {
                    active.tx.is_closed() || matches!(active.child.try_wait(), Ok(Some(_)))
                }
                None => true,
            };
            if needs_spawn {
                if let Some(mut old) = guard.take() {
                    let _ = old.child.kill().await;
                }
                *guard = Some(spawn_child().await?);
            }
            let active = guard.as_ref().expect("just spawned");
            let seq = self.next_seq.fetch_add(1, Ordering::Relaxed) + 1;
            let (resp_tx, resp_rx) = oneshot::channel();
            active.pending.lock().await.insert(seq, resp_tx);
            (seq, active.tx.clone(), resp_rx)
        };

        if tx
            .send(Request {
                seq,
                id: id.to_owned(),
            })
            .is_err()
        {
            self.unload().await;
            return Err(anyhow!("vision worker disconnected before receiving job"));
        }

        match rx.await {
            Ok(result) => result,
            Err(_) => {
                self.unload().await;
                Err(anyhow!("vision worker exited before finishing job"))
            }
        }
    }

    pub async fn is_running(&self) -> bool {
        let mut guard = self.state.lock().await;
        match guard.as_mut() {
            Some(active) => {
                if active.tx.is_closed() || matches!(active.child.try_wait(), Ok(Some(_))) {
                    if let Some(mut old) = guard.take() {
                        let _ = old.child.kill().await;
                    }
                    false
                } else {
                    true
                }
            }
            None => false,
        }
    }

    /// Closes the worker's socket so it exits cleanly and returns all RAM/VRAM
    /// to the OS.
    pub async fn unload(&self) {
        let Some(mut active) = self.state.lock().await.take() else {
            return;
        };
        drop(active.tx);
        let exited = tokio::time::timeout(STOP_TIMEOUT, active.child.wait()).await;
        if exited.is_err() {
            let _ = active.child.kill().await;
            let _ = active.child.wait().await;
        }
        let mut pending = active.pending.lock().await;
        for (_, tx) in pending.drain() {
            let _ = tx.send(Err(anyhow!("vision worker unloaded")));
        }
    }
}

fn socket_path(seq: u64) -> PathBuf {
    std::env::temp_dir().join(format!("atlas-ml-vision-{}-{seq}.sock", std::process::id()))
}

struct SocketCleanup(PathBuf);

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn spawn_child() -> Result<ActiveChild> {
    static SPAWN_ID: AtomicU64 = AtomicU64::new(0);
    let path = socket_path(SPAWN_ID.fetch_add(1, Ordering::Relaxed) + 1);
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)
        .with_context(|| format!("cannot bind vision worker socket {}", path.display()))?;
    let _cleanup = SocketCleanup(path.clone());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("cannot chmod vision worker socket {}", path.display()))?;

    let exe = std::env::current_exe().context("cannot locate atlas-ml executable")?;
    let mut child = Command::new(exe)
        .arg("vision-worker")
        .arg(&path)
        .kill_on_drop(true)
        .spawn()
        .context("cannot spawn atlas-ml vision-worker")?;

    let stream = match tokio::time::timeout(START_TIMEOUT, listener.accept()).await {
        Ok(Ok((stream, _))) => stream,
        Ok(Err(e)) => {
            let _ = child.kill().await;
            return Err(e).context("vision worker accept failed");
        }
        Err(_) => {
            let _ = child.kill().await;
            return Err(anyhow!(
                "vision worker did not connect within {START_TIMEOUT:?}"
            ));
        }
    };
    drop(listener);
    drop(_cleanup);

    let (read_half, mut write_half) = stream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Request>();
    let pending: Pending = Arc::default();

    tokio::spawn(async move {
        while let Some(req) = rx.recv().await {
            let Ok(mut line) = serde_json::to_string(&req) else {
                break;
            };
            line.push('\n');
            if write_half.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if write_half.flush().await.is_err() {
                break;
            }
        }
        let _ = write_half.shutdown().await;
    });

    let pending_reader = pending.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(read_half).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(resp) = serde_json::from_str::<Response>(&line) else {
                tracing::warn!("vision worker sent malformed response");
                continue;
            };
            let result = match resp.outcome.as_str() {
                "done" => Ok(Outcome::Done),
                "not_ready" => Ok(Outcome::NotReady),
                _ => Err(anyhow!(
                    "{}",
                    resp.error
                        .unwrap_or_else(|| "vision worker job failed".into())
                )),
            };
            if let Some(waiter) = pending_reader.lock().await.remove(&resp.seq) {
                let _ = waiter.send(result);
            }
        }
        let mut map = pending_reader.lock().await;
        for (_, waiter) in map.drain() {
            let _ = waiter.send(Err(anyhow!("vision worker connection closed")));
        }
    });

    Ok(ActiveChild { child, tx, pending })
}

/// Entrypoint for `atlas-ml vision-worker <socket-path>`.
pub async fn serve(worker: Arc<Worker>, socket: &Path) -> Result<()> {
    let stream = UnixStream::connect(socket)
        .await
        .with_context(|| format!("cannot connect to {}", socket.display()))?;
    let (read_half, mut write_half) = stream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Response>();

    let writer = tokio::spawn(async move {
        while let Some(resp) = rx.recv().await {
            let Ok(mut line) = serde_json::to_string(&resp) else {
                break;
            };
            line.push('\n');
            if write_half.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if write_half.flush().await.is_err() {
                break;
            }
        }
        let _ = write_half.shutdown().await;
    });

    let engines: super::Shared = Arc::default();
    let slots = Arc::new(Semaphore::new(worker.cfg.vision_jobs));
    let mut lines = BufReader::new(read_half).lines();

    while let Ok(Some(line)) = lines.next_line().await {
        let req: Request = match serde_json::from_str(&line) {
            Ok(req) => req,
            Err(e) => {
                tracing::warn!("ignoring malformed vision request: {e}");
                continue;
            }
        };
        let permit = slots.clone().acquire_owned().await.expect("semaphore open");
        let (worker, engines, tx) = (worker.clone(), engines.clone(), tx.clone());
        tokio::spawn(async move {
            let resp = match super::run(&worker, &engines, &req.id).await {
                Ok(Outcome::Done) => Response {
                    seq: req.seq,
                    outcome: "done".into(),
                    error: None,
                },
                Ok(Outcome::NotReady) => Response {
                    seq: req.seq,
                    outcome: "not_ready".into(),
                    error: None,
                },
                Err(e) => Response {
                    seq: req.seq,
                    outcome: "error".into(),
                    error: Some(format!("{e:#}")),
                },
            };
            let _ = tx.send(resp);
            drop(permit);
        });
    }

    let _ = slots.acquire_many(worker.cfg.vision_jobs as u32).await;
    drop(tx);
    let _ = writer.await;
    tracing::info!("vision models unloaded");
    Ok(())
}
