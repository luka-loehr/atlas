//! Only use service-specific credentials and routes. Never send these requests
//! through the caller's ambient HTTP proxy or follow a redirect with a token.
use std::env;
use std::net::Ipv4Addr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, Method, RequestBuilder};
use serde::Deserialize;
use tokio::io::{copy_bidirectional, join};
use tokio::net::TcpListener;
use tokio::process::Command;
use url::{Host, Url};

#[derive(Default, Deserialize)]
struct Config {
    url: Option<String>,
    token: Option<String>,
    proxy: Option<String>,
    tailscale_bin: Option<PathBuf>,
    tailscale_socket: Option<PathBuf>,
}

pub(super) enum Service {
    Render,
    Phone,
}

pub(super) struct Transport {
    http: Client,
    base: Url,
    token: String,
}

impl Transport {
    pub async fn connect(service: Service) -> Result<Self> {
        let (name, route) = match service {
            Service::Render => ("render", "render"),
            Service::Phone => ("phone", "phones"),
        };
        let prefix = format!("ATLAS_{}", name.to_ascii_uppercase());
        let path = PathBuf::from(env::var_os("HOME").context("HOME is unset")?)
            .join(format!(".config/atlas/{name}.json"));
        let mut cfg = match path.symlink_metadata() {
            Ok(m) => {
                ensure!(
                    m.is_file() && m.permissions().mode() & 0o077 == 0,
                    "{name}.json must be a regular file with mode 0600"
                );
                serde_json::from_slice::<Config>(&std::fs::read(path)?)
                    .with_context(|| format!("invalid {name}.json"))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(e.into()),
        };
        let override_token = env::var(format!("{prefix}_TOKEN")).ok();
        if let Ok(url) = env::var(format!("{prefix}_URL")) {
            if cfg.url.as_deref() != Some(&url) && override_token.is_none() {
                bail!("supply {prefix}_TOKEN when overriding the saved {name} URL");
            }
            cfg.url = Some(url);
        }
        let proxy = env::var(format!("{prefix}_PROXY")).ok().or(cfg.proxy);
        let url = cfg
            .url
            .as_deref()
            .with_context(|| format!("set {prefix}_URL or configure {name}.json"))?;
        let mut url = Url::parse(url).with_context(|| format!("invalid {name} URL"))?;
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none(),
            "{name} URL must be an HTTP(S) origin"
        );
        let token = override_token
            .or(cfg.token)
            .filter(|s| !s.trim().is_empty())
            .with_context(|| format!("set {prefix}_TOKEN or configure {name}.json"))?;
        let mut builder = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(300))
            .timeout(Duration::from_secs(7200));
        match (proxy, cfg.tailscale_bin, cfg.tailscale_socket) {
            (Some(proxy), None, None) => {
                let proxy =
                    Url::parse(&proxy).with_context(|| format!("invalid {name} proxy URL"))?;
                ensure!(
                    matches!(proxy.scheme(), "socks5" | "socks5h"),
                    "{name} proxy must use socks5 or socks5h"
                );
                builder = builder.proxy(reqwest::Proxy::all(proxy)?);
            }
            (None, Some(bin), Some(socket)) => url = userspace(&url, bin, socket).await?,
            (None, None, None) => {}
            _ => bail!("choose a SOCKS proxy or both tailscale_bin and tailscale_socket"),
        }
        url.set_path(&format!("/v1/{route}"));
        Ok(Self {
            http: builder.build()?,
            base: url,
            token,
        })
    }

    pub fn request(&self, method: Method, parts: &[&str]) -> Result<RequestBuilder> {
        let mut url = self.base.clone();
        let mut path = url
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid API URL"))?;
        for &part in parts {
            ensure!(
                !matches!(part, "" | "." | "..")
                    && !part.contains(['/', '\\'])
                    && !part.chars().any(char::is_control),
                "invalid path segment"
            );
            path.push(part);
        }
        drop(path);
        Ok(self.http.request(method, url).bearer_auth(&self.token))
    }
}

// For userspace-only peers without a SOCKS listener, bridge each HTTP
// connection to the configured Tailscale daemon for this command's lifetime.
async fn userspace(url: &Url, bin: PathBuf, socket: PathBuf) -> Result<Url> {
    ensure!(
        bin.is_absolute() && socket.is_absolute(),
        "Tailscale paths must be absolute"
    );
    let Some(Host::Ipv4(ip)) = url.host() else {
        bail!("tailscale nc requires a numeric tailnet IPv4 address")
    };
    ensure!(
        url.scheme() == "http" && ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1]),
        "tailscale nc requires an HTTP tailnet IPv4 address"
    );
    let port = url
        .port_or_known_default()
        .context("missing port")?
        .to_string();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let local = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let child = Command::new(&bin)
                .env_clear()
                .arg("--socket")
                .arg(&socket)
                .args(["nc", &ip.to_string(), &port])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn();
            let Ok(mut child) = child else {
                eprintln!("failed to start tailscale nc");
                break;
            };
            tokio::spawn(async move {
                if let (Some(reader), Some(writer)) = (child.stdout.take(), child.stdin.take()) {
                    let _ = copy_bidirectional(&mut stream, &mut join(reader, writer)).await;
                }
                let _ = child.kill().await;
            });
        }
    });
    Ok(local)
}
