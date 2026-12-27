//! ADB output can contain private information. Return fixed error messages and
//! cap reads, execution time and recording size before returning any result.
use crate::{
    actions::{self, Recording},
    api::{Error, Result},
};
use axum::http::StatusCode;
use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
    process::Command,
    time::timeout,
};

const MIB: u64 = 1024 * 1024;
const MAX_VIDEO: u64 = 224 * MIB;
pub const FAILED: Error = Error(StatusCode::BAD_GATEWAY, "phone operation failed");
const TIMED_OUT: Error = Error(StatusCode::GATEWAY_TIMEOUT, "phone operation timed out");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Connection {
    #[default]
    Unavailable,
    Disconnected,
    Offline,
    Unauthorized,
    Ready(u64),
}

impl Connection {
    pub fn status(self) -> &'static str {
        match self {
            Self::Ready(_) => "ready",
            Self::Offline => "offline",
            Self::Disconnected => "disconnected",
            Self::Unauthorized => "unauthorized",
            Self::Unavailable => "unavailable",
        }
    }

    pub fn transport(self) -> Result<u64> {
        if let Self::Ready(id) = self {
            Ok(id)
        } else {
            Err(Error(StatusCode::SERVICE_UNAVAILABLE, "phone is not ready"))
        }
    }
}

fn usb(field: &str) -> bool {
    // ADB's libusb backend may omit the usb: prefix from a bus-port path.
    let path = field.strip_prefix("usb:").unwrap_or(field);
    let decimal = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    path.split_once('-')
        .is_some_and(|(bus, port)| decimal(bus) && port.split('.').all(decimal))
}

pub fn connection(listing: Option<&str>, serial: &str) -> Connection {
    let Some(listing) = listing else {
        return Connection::Unavailable;
    };
    let mut matched = listing
        .lines()
        .map(str::split_ascii_whitespace)
        .filter(|parts| parts.clone().next() == Some(serial));
    let Some(mut parts) = matched.next() else {
        return Connection::Disconnected;
    };
    if matched.next().is_some() {
        return Connection::Unavailable;
    }
    let state = parts.nth(1);
    if state == Some("unauthorized") {
        return Connection::Unauthorized;
    }
    if state != Some("device") {
        return Connection::Offline;
    }
    if !parts.clone().any(usb) {
        return Connection::Unavailable;
    }
    match parts.find_map(|s| s.strip_prefix("transport_id:")?.parse::<u64>().ok()) {
        Some(id) if id > 0 => Connection::Ready(id),
        _ => Connection::Unavailable,
    }
}

// Transport IDs can be reused after the managed ADB server restarts. Bind
// leases to the socket incarnation and target every operation by USB serial.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Bridge(u64, u64, i64, i64);

#[derive(Clone, Copy)]
pub struct Target<'a> {
    pub serial: &'a str,
    pub bridge: Bridge,
}

// Android can print a resolver or an error instead of a component. Accept
// only a Java class in the exact approved package returned by resolve-activity.
pub fn launcher<'a>(output: &'a str, package: &str) -> Result<&'a str> {
    let component = output.trim().lines().last().ok_or(FAILED)?;
    let (found, class) = component.split_once('/').ok_or(FAILED)?;
    let class = class.strip_prefix('.').unwrap_or(class);
    if found != package
        || class.len() > 512
        || !class.split('.').all(|name| {
            let mut bytes = name.bytes();
            bytes
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
    {
        return Err(FAILED);
    }
    Ok(component)
}

pub struct Adb {
    pub binary: PathBuf,
    pub socket: PathBuf,
}

impl Adb {
    pub fn from_env() -> anyhow::Result<Self> {
        let binary = std::env::var_os("ADB")
            .map(PathBuf::from)
            .unwrap_or_else(|| "/usr/bin/adb".into());
        anyhow::ensure!(
            binary.is_absolute() && binary.is_file(),
            "ADB must be an absolute executable path"
        );
        let address = std::env::var("ADB_SERVER_SOCKET")
            .unwrap_or_else(|_| "localfilesystem:/run/atlas-phone/adb.sock".into());
        let Some(path) = address.strip_prefix("localfilesystem:/") else {
            anyhow::bail!("ADB_SERVER_SOCKET must use a private localfilesystem socket")
        };
        let socket = PathBuf::from("/").join(path);
        Ok(Self { binary, socket })
    }

    pub fn bridge(&self) -> Option<Bridge> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let m = std::fs::symlink_metadata(&self.socket).ok()?;
        m.file_type()
            .is_socket()
            .then(|| Bridge(m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
    }

    fn command(&self, target: Option<Target<'_>>) -> Result<Command> {
        let bridge = self.bridge().ok_or(FAILED)?;
        let mut cmd = Command::new(&self.binary);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .env_remove("ADB_TRACE")
            .env_remove("ANDROID_SERIAL")
            .env("ADB_MDNS_AUTO_CONNECT", "0");
        cmd.env(
            "ADB_SERVER_SOCKET",
            format!("localfilesystem:{}", self.socket.display()),
        );
        if let Some(target) = target {
            if bridge != target.bridge {
                return Err(FAILED);
            }
            cmd.arg("-s").arg(target.serial);
        }
        Ok(cmd)
    }

    async fn read(
        &self,
        id: Option<Target<'_>>,
        args: &[&str],
        seconds: u64,
        cap: u64,
    ) -> Result<Vec<u8>> {
        timeout(Duration::from_secs(seconds), async {
            let mut child = self.command(id)?.args(args).spawn().map_err(|_| FAILED)?;
            let mut data = Vec::new();
            let n = child
                .stdout
                .take()
                .ok_or(FAILED)?
                .take(cap + 1)
                .read_to_end(&mut data)
                .await
                .map_err(|_| FAILED)?;
            if n as u64 > cap || !child.wait().await.map_err(|_| FAILED)?.success() {
                return Err(FAILED);
            }
            Ok(data)
        })
        .await
        .map_err(|_| TIMED_OUT)?
    }

    pub async fn devices(&self) -> Option<(Bridge, String)> {
        let bridge = self.bridge()?;
        let data = self
            .read(None, &["devices", "-l"], 5, 64 * 1024)
            .await
            .ok()?;
        if self.bridge()? != bridge {
            return None;
        }
        Some((bridge, String::from_utf8(data).ok()?))
    }

    // Only fixed operations and validated words are passed by callers.
    pub async fn shell(&self, id: Target<'_>, words: &[&str], seconds: u64) -> Result<Vec<u8>> {
        let mut argv = vec!["shell", "-n", "-T"];
        argv.extend_from_slice(words);
        self.read(Some(id), &argv, seconds, 64 * 1024).await
    }

    pub async fn action(&self, id: Target<'_>, mut command: actions::Command) -> Result<()> {
        if let Some(package) = command.check_package {
            let listing = self
                .shell(
                    id,
                    &[
                        "pm", "list", "packages", "-3", "--user", "current", &package,
                    ],
                    8,
                )
                .await?;
            if !String::from_utf8_lossy(&listing)
                .lines()
                .any(|line| line.strip_prefix("package:") == Some(&package))
            {
                return Err(Error(
                    StatusCode::FORBIDDEN,
                    "application must be installed and third-party",
                ));
            }
            if command.launch {
                let listing = self
                    .shell(
                        id,
                        &[
                            "cmd",
                            "package",
                            "resolve-activity",
                            "--brief",
                            "--user",
                            "current",
                            "-a",
                            "android.intent.action.MAIN",
                            "-c",
                            "android.intent.category.LAUNCHER",
                            "-p",
                            &package,
                        ],
                        8,
                    )
                    .await?;
                let component =
                    launcher(std::str::from_utf8(&listing).map_err(|_| FAILED)?, &package)?;
                command.args.extend(["-n".into(), component.into()]);
            }
        }
        if let Some(uri) = command.share {
            let kind = crate::media::shared_kind(self, id, &uri).await?;
            command.args.extend(["-t".into(), kind.mime().into()]);
        }
        let args = command.args.iter().map(String::as_str).collect::<Vec<_>>();
        let output = self.shell(id, &args, 16).await?;
        if String::from_utf8_lossy(&output)
            .lines()
            .any(|line| line.starts_with("Error") || line.starts_with("Exception"))
        {
            return Err(FAILED);
        }
        Ok(())
    }

    pub async fn screen(&self, id: Target<'_>) -> Result<Vec<u8>> {
        let data = self
            .read(Some(id), &["exec-out", "screencap", "-p"], 12, 32 * MIB)
            .await?;
        if !data.starts_with(b"\x89PNG\r\n\x1a\n") || !data.ends_with(b"IEND\xaeB\x60\x82") {
            return Err(FAILED);
        }
        Ok(data)
    }

    async fn clean<T>(&self, id: Target<'_>, path: &str, result: Result<T>) -> Result<T> {
        self.shell(id, &["rm", "-f", path], 5).await?;
        result
    }

    pub async fn ui(&self, id: Target<'_>) -> Result<Vec<u8>> {
        let path = format!("/data/local/tmp/atlas-{:032x}.xml", rand::random::<u128>());
        let result = async {
            self.shell(id, &["uiautomator", "dump", &path], 20).await?;
            let data = self
                .read(Some(id), &["exec-out", "cat", &path], 8, 8 * MIB)
                .await?;
            let xml = std::str::from_utf8(&data).map_err(|_| FAILED)?.trim();
            if !xml.starts_with("<?xml")
                || !xml.contains("<hierarchy")
                || !xml.ends_with("</hierarchy>")
            {
                return Err(FAILED);
            }
            Ok(data)
        }
        .await;
        self.clean(id, &path, result).await
    }

    async fn video(&self, id: Target<'_>, path: &str) -> Result<(File, u64)> {
        let mut file = temporary()?;
        let mut child = self
            .command(Some(id))?
            .args(["exec-out", "cat", path])
            .spawn()
            .map_err(|_| FAILED)?;
        let mut src = child.stdout.take().ok_or(FAILED)?.take(MAX_VIDEO + 1);
        let n = tokio::io::copy(&mut src, &mut file)
            .await
            .map_err(|_| FAILED)?;
        if n > MAX_VIDEO || !child.wait().await.map_err(|_| FAILED)?.success() {
            return Err(FAILED);
        }
        let header = header(&mut file).await?;
        if &header[4..8] != b"ftyp" {
            return Err(FAILED);
        }
        Ok((file, n))
    }

    pub async fn record(&self, id: Target<'_>, spec: Recording) -> Result<(File, u64)> {
        let path = format!("/data/local/tmp/atlas-{:032x}.mp4", rand::random::<u128>());
        let result = async {
            self.shell(
                id,
                &[
                    "screenrecord",
                    "--time-limit",
                    &spec.seconds.to_string(),
                    "--bit-rate",
                    &(spec.bitrate_mbps * 1_000_000).to_string(),
                    &path,
                ],
                spec.seconds + 15,
            )
            .await?;
            timeout(Duration::from_secs(60), self.video(id, &path))
                .await
                .map_err(|_| TIMED_OUT)?
        }
        .await;
        self.clean(id, &path, result).await
    }

    // Source is an already validated, unlinked temporary file. The remote
    // pathname is entirely generated by the service in its own staging folder.
    pub async fn send(&self, id: Target<'_>, file: File, path: &str) -> Result<()> {
        let input = file.into_std().await;
        let mut cmd = self.command(Some(id))?;
        cmd.args(["shell", "-T", "cat", ">", path])
            .stdin(input)
            .stdout(Stdio::null());
        let status = timeout(Duration::from_secs(150), cmd.status())
            .await
            .map_err(|_| TIMED_OUT)?
            .map_err(|_| FAILED)?;
        if !status.success() {
            return Err(FAILED);
        }
        Ok(())
    }
}

pub fn temporary() -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = std::env::temp_dir().join(format!("phone-{:032x}", rand::random::<u128>()));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|_| FAILED)?;
    std::fs::remove_file(path).map_err(|_| FAILED)?;
    Ok(File::from_std(file))
}

pub async fn header(file: &mut File) -> Result<[u8; 12]> {
    file.rewind().await.map_err(|_| FAILED)?;
    let mut header = [0; 12];
    file.read_exact(&mut header)
        .await
        .map_err(|_| Error::invalid("media header too short"))?;
    file.rewind().await.map_err(|_| FAILED)?;
    Ok(header)
}
