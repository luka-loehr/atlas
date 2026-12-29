//! Tailnet-only, single-host scheduler. The photo API and its credentials are
//! intentionally absent from this process.
mod api;
mod model;
mod progress;
mod scheduler;
mod worker;

use anyhow::{Context, Result, ensure};
use axum::{Router, routing::get};
use model::{GIB, Queue};
use serde::Deserialize;
use std::{
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
};
use tokio::sync::{Mutex, Notify, Semaphore};

#[derive(Deserialize)]
struct Client {
    owner: String,
    #[serde(default)]
    monitor: bool,
    ip: Ipv4Addr,
    sha256: String,
    #[serde(default = "model::worker_uid")]
    uid: u32,
    #[serde(default)]
    libraries: std::collections::BTreeMap<String, PathBuf>,
}
#[derive(Deserialize)]
struct Config {
    listen: SocketAddr,
    root: PathBuf,
    image: String,
    clients: Vec<Client>,
    #[serde(default = "parallel")]
    parallel: usize,
    #[serde(default = "reserve")]
    reserve_mib: u64,
    #[serde(default = "memory")]
    memory_mib: u64,
    #[serde(default = "cpus")]
    cpus: u32,
    #[serde(default = "blender")]
    blender: PathBuf,
    #[serde(default)]
    cuda: Option<PathBuf>,
    #[serde(default)]
    manage_ml: bool,
}
fn parallel() -> usize {
    3
}
fn reserve() -> u64 {
    512
}
fn memory() -> u64 {
    5120
}
fn cpus() -> u32 {
    6
}
fn blender() -> PathBuf {
    "/opt/blender".into()
}

fn tailnet(ip: Ipv4Addr) -> bool {
    u32::from(ip) >> 22 == u32::from(Ipv4Addr::new(100, 64, 0, 0)) >> 22
}
impl Config {
    fn client(&self, owner: &str) -> Option<&Client> {
        self.clients.iter().find(|c| c.owner == owner)
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            matches!(self.listen.ip(),std::net::IpAddr::V4(ip) if tailnet(ip)),
            "listen on the Tailscale IPv4 address"
        );
        ensure!(
            (1..=8).contains(&self.parallel) && self.cpus > 0 && self.memory_mib >= 512,
            "invalid resource settings"
        );
        for p in [&self.root, &self.blender]
            .into_iter()
            .chain(self.cuda.iter())
        {
            ensure!(
                p.is_absolute() && p.is_dir() && !p.to_string_lossy().contains(','),
                "invalid mount directory"
            );
        }
        ensure!(
            !self.image.is_empty() && !self.image.starts_with('-') && !self.clients.is_empty(),
            "missing image or clients"
        );
        let mut seen = std::collections::HashSet::new();
        for c in &self.clients {
            ensure!(
                c.uid >= 1000 && c.uid < u32::MAX && c.uid != unsafe { libc::geteuid() },
                "invalid worker uid"
            );
            for (name, path) in &c.libraries {
                ensure!(
                    !name.is_empty()
                        && name.len() <= 64
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                        && path.is_absolute()
                        && path.components().count() >= 3
                        && !path.to_string_lossy().contains(',')
                        && !path
                            .components()
                            .any(|c| matches!(c, std::path::Component::ParentDir)),
                    "invalid library"
                );
            }
            ensure!(
                tailnet(c.ip)
                    && c.sha256.len() == 64
                    && c.sha256.bytes().all(|b| b.is_ascii_hexdigit())
                    && !c.owner.is_empty()
                    && c.owner.len() <= 64
                    && c.owner
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                    && seen.insert(&c.owner),
                "invalid or duplicate client"
            );
        }
        Ok(())
    }
}
struct App {
    config: Config,
    queue: Mutex<Queue>,
    wake: Notify,
    uploads: Arc<Semaphore>,
    capacity: u64,
    metrics: Mutex<serde_json::Value>,
    admission: Mutex<scheduler::Admission>,
}
type Shared = Arc<App>;

fn router(s: Shared) -> Router {
    Router::new()
        .route("/v1/render", get(api::info))
        .route("/v1/render/jobs", get(api::list).post(api::submit))
        .route("/v1/render/jobs/{id}", get(api::status).delete(api::purge))
        .route("/v1/render/jobs/{id}/logs", get(api::logs))
        .route(
            "/v1/render/jobs/{id}/cancel",
            axum::routing::post(api::cancel),
        )
        .route("/v1/render/jobs/{id}/files/{*path}", get(api::download))
        .route_layer(axum::middleware::from_fn_with_state(s.clone(), api::auth))
        .with_state(s)
}

#[tokio::main(worker_threads = 3)]
async fn main() -> Result<()> {
    let path = std::env::args_os()
        .nth(1)
        .context("usage: atlas-renderd CONFIG.json")?;
    let config: Config = serde_json::from_slice(&std::fs::read(path)?)?;
    config.validate()?;
    let addr = config.listen;
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)?;
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    #[cfg(target_os = "linux")]
    socket.bind_device(Some(b"tailscale0"))?;
    ensure!(cfg!(target_os = "linux"), "the worker requires Linux");
    socket.bind(&addr.into())?;
    socket.listen(128)?;
    let listener = tokio::net::TcpListener::from_std(socket.into())?;
    let q = model::load(&config.root)?;
    let gpu = worker::gpu().await?;
    let capacity = gpu.total.saturating_sub(config.reserve_mib);
    ensure!(capacity >= 512, "insufficient VRAM");
    let state = Arc::new(App {
        config,
        queue: Mutex::new(q),
        wake: Notify::new(),
        capacity,
        uploads: Arc::new(Semaphore::new(3)),
        metrics: Mutex::new(serde_json::to_value(gpu)?),
        admission: Mutex::new(scheduler::Admission::default()),
    });
    scheduler::recover(&state).await?;
    let schedule = scheduler::run(state.clone());
    let server = async {
        axum::serve(
            listener,
            router(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    };
    tokio::select! {r=schedule=>r,r=server=>Ok(r?)}
}

#[cfg(test)]
mod tests {
    #[test]
    fn range() {
        for (ip, ok) in [
            ("100.64.0.1", true),
            ("100.127.255.255", true),
            ("100.128.0.1", false),
            ("127.0.0.1", false),
            ("0.0.0.0", false),
        ] {
            assert_eq!(super::tailnet(ip.parse().unwrap()), ok)
        }
    }
}
