//! A small authenticated interface to operator-authorized Android USB devices.
mod actions;
mod adb;
mod api;
mod auth;
mod media;
mod session;

use adb::Adb;
use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    extract::DefaultBodyLimit,
    routing::{get, post},
};
use serde::Deserialize;
use session::Phone;
use std::{
    collections::{BTreeMap, HashSet},
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Client {
    owner: String,
    ip: Ipv4Addr,
    sha256: String,
    devices: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Device {
    name: String,
    serial: String,
    #[serde(default)]
    packages: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    listen: SocketAddr,
    clients: Vec<Client>,
    devices: Vec<Device>,
}

fn identifier(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

fn package(value: &str) -> bool {
    value.len() <= 255
        && value.contains('.')
        && value.split('.').all(|part| {
            let mut bytes = part.bytes();
            bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
                && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

impl Config {
    fn validate(&self) -> Result<()> {
        ensure!(
            matches!(self.listen,SocketAddr::V4(a) if auth::tailnet(*a.ip()) && a.port()!=0),
            "listen on a Tailscale IPv4 address"
        );
        ensure!(
            !self.devices.is_empty() && !self.clients.is_empty(),
            "configure devices and clients"
        );
        let (mut names, mut serials) = (HashSet::new(), HashSet::new());
        for d in &self.devices {
            ensure!(
                identifier(&d.name) && names.insert(&d.name),
                "invalid or duplicate device alias"
            );
            ensure!(
                (1..=128).contains(&d.serial.len())
                    && !d.serial.starts_with("emulator-")
                    && d.serial
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
                    && serials.insert(&d.serial),
                "invalid or duplicate USB serial"
            );
            ensure!(
                d.packages.iter().all(|v| package(v)),
                "invalid application ID"
            );
        }
        let (mut owners, mut hashes) = (HashSet::new(), HashSet::new());
        for c in &self.clients {
            ensure!(
                identifier(&c.owner)
                    && owners.insert(&c.owner)
                    && auth::tailnet(c.ip)
                    && c.sha256.len() == 64
                    && c.sha256
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    && hashes.insert(&c.sha256),
                "invalid or duplicate client"
            );
            ensure!(
                !c.devices.is_empty() && c.devices.iter().all(|name| names.contains(name)),
                "invalid device scope"
            );
        }
        Ok(())
    }
}

struct App {
    clients: Vec<Client>,
    phones: BTreeMap<String, Arc<Phone>>,
    adb: Adb,
    polling: tokio::sync::Mutex<()>,
}
type Shared = Arc<App>;

impl App {
    fn new(config: Config, adb: Adb) -> Shared {
        Arc::new(Self {
            clients: config.clients,
            adb,
            polling: tokio::sync::Mutex::new(()),
            phones: config
                .devices
                .into_iter()
                .map(|d| (d.name.clone(), Arc::new(Phone::new(d))))
                .collect(),
        })
    }

    async fn refresh(&self) {
        let _poll = self.polling.lock().await;
        let listing = self.adb.devices().await;
        let bridge = listing.as_ref().map(|(bridge, _)| *bridge);
        let text = listing.as_ref().map(|(_, text)| text.as_str());
        for phone in self.phones.values() {
            phone.observe(adb::connection(text, &phone.device.serial), bridge);
        }
    }

    async fn monitor(self: Arc<Self>) {
        loop {
            self.refresh().await;
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }
}

fn router(state: Shared) -> Router {
    Router::new()
        .route("/v1/phones", get(api::list))
        .route("/v1/phones/{name}", get(api::detail))
        .route(
            "/v1/phones/{name}/lease",
            post(api::lease).delete(api::release),
        )
        .route("/v1/phones/{name}/action", post(api::action))
        .route("/v1/phones/{name}/screen", get(api::screen))
        .route("/v1/phones/{name}/ui", get(api::ui))
        .route("/v1/phones/{name}/record", post(api::record))
        .route("/v1/phones/{name}/media/{filename}", post(api::upload))
        .layer(DefaultBodyLimit::max(4096))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::authorize,
        ))
        .with_state(state)
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    const USAGE: &str = "usage: atlas-phoned [--check-config] CONFIG.json";
    let mut args = std::env::args_os().skip(1);
    let first = args.next().context(USAGE)?;
    let check_only = first == "--check-config";
    let path = if check_only {
        args.next().context(USAGE)?
    } else {
        first
    };
    ensure!(args.next().is_none(), USAGE);
    let config: Config =
        serde_json::from_slice(&std::fs::read(path)?).context("read phone configuration")?;
    config.validate()?;
    if check_only {
        return Ok(());
    }
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)?;
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    #[cfg(target_os = "linux")]
    socket.bind_device(Some(b"tailscale0"))?;
    ensure!(cfg!(target_os = "linux"), "phone service requires Linux");
    socket.bind(&config.listen.into())?;
    socket.listen(64)?;
    let listener = tokio::net::TcpListener::from_std(socket.into())?;
    let state = App::new(config, Adb::from_env()?);
    let monitor = state.clone().monitor();
    let server = async {
        axum::serve(
            listener,
            router(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    };
    tokio::select! {
        r=server=>Ok(r?),
        _=monitor=>anyhow::bail!("phone monitor stopped")
    }
}

#[cfg(test)]
mod tests;
