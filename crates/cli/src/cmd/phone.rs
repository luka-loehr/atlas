//! Typed controls for leased devices. The CLI never acquires an implicit lease.
use std::io::{self, Read};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use reqwest::{Method, RequestBuilder};
use serde_json::{Value, json};

use super::download::{self, Expect};
use super::transport::{Service, Transport};
use super::{argv_with_name, print_json, run_async};
use crate::client::check_response;

#[derive(Parser)]
#[command(
    name = "atlas phone",
    about = "Control an authorized phone over Tailscale",
    after_help = "Use ATLAS_PHONE_URL and ATLAS_PHONE_TOKEN or ~/.config/atlas/phone.json (0600). Acquire a lease before controlling or capturing a device and release it when done."
)]
struct Cli {
    /// Emit compact JSON
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Command,
}

const KEYS: [&str; 18] = [
    "home",
    "back",
    "enter",
    "recent",
    "tab",
    "escape",
    "space",
    "delete",
    "paste",
    "up",
    "down",
    "left",
    "right",
    "center",
    "menu",
    "volume-up",
    "volume-down",
    "volume-mute",
];

#[derive(Subcommand)]
enum Command {
    /// List accessible devices and leases
    #[command(alias = "ls")]
    List,
    /// Inspect device status, lease and allowed packages
    Status { name: String },
    /// Acquire or renew an exclusive lease
    Lease {
        name: String,
        #[arg(long, default_value_t=120, value_parser=clap::value_parser!(u16).range(1..=900))]
        seconds: u16,
    },
    /// Release your lease
    Release { name: String },
    /// Tap screen coordinates
    Tap { name: String, x: u16, y: u16 },
    /// Swipe between screen coordinates
    Swipe {
        name: String,
        x: u16,
        y: u16,
        x2: u16,
        y2: u16,
        #[arg(long, default_value_t=300, value_parser=clap::value_parser!(u16).range(1..=10000))]
        duration_ms: u16,
    },
    /// Send an allowed navigation, editing or volume key
    Key {
        name: String,
        #[arg(value_parser=KEYS, ignore_case=true)]
        key: String,
    },
    /// Type a single line read from standard input
    Text { name: String },
    /// Start an allowed application
    Launch { name: String, package: String },
    /// Stop an allowed application
    Stop { name: String, package: String },
    /// Open an HTTPS link in an allowed application
    Open {
        name: String,
        package: String,
        url: String,
    },
    /// Open an allowed app's share composer for an uploaded media URI
    Share {
        name: String,
        package: String,
        uri: String,
    },
    /// Wake the display
    Wake { name: String },
    /// Put the display to sleep
    Sleep { name: String },
    /// Set rotation to 0, 90, 180 or 270 degrees
    Rotate { name: String, degrees: u16 },
    /// Restore automatic rotation
    ResetRotation { name: String },
    /// Upload an MP4, PNG, JPEG or WebP file (up to 512 MiB)
    Upload {
        name: String,
        file: PathBuf,
        /// Override the destination filename, including its extension
        #[arg(long = "name")]
        filename: Option<String>,
    },
    /// Write a PNG screenshot to a new file
    Screen {
        name: String,
        #[arg(short, long)]
        out: PathBuf,
    },
    /// Write the current UI hierarchy to a new XML file
    Ui {
        name: String,
        #[arg(short, long)]
        out: PathBuf,
    },
    /// Write a screen recording to a new MP4 file
    Record {
        name: String,
        #[arg(long, default_value_t=10, value_parser=clap::value_parser!(u16).range(1..=90))]
        seconds: u16,
        #[arg(long, default_value_t=8, value_parser=clap::value_parser!(u16).range(1..=16))]
        bitrate_mbps: u16,
        #[arg(short, long)]
        out: PathBuf,
    },
}

pub fn run(args: &[String]) {
    let cli = Cli::parse_from(argv_with_name("phone", args));
    run_async(exec(cli));
}

fn input(reader: impl Read) -> Result<String> {
    let mut text = String::new();
    reader.take(259).read_to_string(&mut text)?;
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    ensure!(
        (1..=256).contains(&text.len())
            && text
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b" .,_@:+-/=".contains(&c)),
        "provide 1–256 ASCII letters, digits, spaces or .,_@:+-/= on stdin"
    );
    Ok(text)
}

fn media_type(filename: &str) -> Result<&'static str> {
    let (stem, ext) = filename
        .rsplit_once('.')
        .context("missing media extension")?;
    ensure!(
        (1..=96).contains(&stem.len())
            && stem
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c)),
        "set --name to a filename with 1–96 ASCII letters, digits, underscores or hyphens and a media extension"
    );
    match ext.to_ascii_lowercase().as_str() {
        "mp4" => Ok("video/mp4"),
        "png" => Ok("image/png"),
        "jpg" | "jpeg" => Ok("image/jpeg"),
        "webp" => Ok("image/webp"),
        _ => anyhow::bail!("expected an mp4, png, jpg, jpeg or webp extension"),
    }
}

async fn exec(cli: Cli) -> Result<()> {
    let api = Transport::connect(Service::Phone).await?;
    let request = |method, path: &[&str]| -> Result<RequestBuilder> {
        if let Some(name) = path.first() {
            ensure!(
                (1..=64).contains(&name.len())
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)),
                "invalid phone name"
            );
        }
        Ok(api.request(method, path)?.timeout(Duration::from_secs(60)))
    };
    let action = |name: &str, body: Value| -> Result<RequestBuilder> {
        Ok(request(Method::POST, &[name, "action"])?.json(&body))
    };
    let capture = |req, path: PathBuf, mime| async move {
        let saved = download::save(req, &path, Expect::Media(mime)).await?;
        print_json(&saved, cli.json)
    };
    let req = match cli.cmd {
        Command::List => request(Method::GET, &[])?,
        Command::Status { name } => request(Method::GET, &[&name])?,
        Command::Lease { name, seconds } => {
            request(Method::POST, &[&name, "lease"])?.json(&json!({"seconds":seconds}))
        }
        Command::Release { name } => request(Method::DELETE, &[&name, "lease"])?,
        Command::Tap { name, x, y } => {
            ensure!(
                x < 16384 && y < 16384,
                "coordinates must be between 0 and 16383"
            );
            action(&name, json!({"action":"tap","x":x,"y":y}))?
        }
        Command::Swipe {
            name,
            x,
            y,
            x2,
            y2,
            duration_ms,
        } => {
            ensure!(
                [x, y, x2, y2].iter().all(|&n| n < 16384),
                "coordinates must be between 0 and 16383"
            );
            action(
                &name,
                json!({"action":"swipe","x":x,"y":y,"x2":x2,"y2":y2,"duration_ms":duration_ms}),
            )?
        }
        Command::Key { name, key } => action(
            &name,
            json!({"action":"key","key":key.to_ascii_lowercase()}),
        )?,
        Command::Text { name } => action(
            &name,
            json!({"action":"text","text":input(io::stdin().lock())?}),
        )?,
        Command::Launch { name, package } => {
            action(&name, json!({"action":"launch","package":package}))?
        }
        Command::Stop { name, package } => {
            action(&name, json!({"action":"stop","package":package}))?
        }
        Command::Open { name, package, url } => {
            ensure!(
                url.starts_with("https://")
                    && url.len() <= 2048
                    && url::Url::parse(&url).is_ok_and(|v| v.host_str().is_some()
                        && v.username().is_empty()
                        && v.password().is_none()),
                "provide a valid HTTPS link without credentials"
            );
            action(&name, json!({"action":"open","package":package,"url":url}))?
        }
        Command::Share { name, package, uri } => {
            ensure!(
                [
                    "content://media/external/video/media/",
                    "content://media/external/images/media/"
                ]
                .iter()
                .any(|base| uri
                    .strip_prefix(base)
                    .is_some_and(|id| !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()))),
                "provide the media URI returned by upload"
            );
            action(&name, json!({"action":"share","package":package,"uri":uri}))?
        }
        Command::Wake { name } => action(&name, json!({"action":"wake"}))?,
        Command::Sleep { name } => action(&name, json!({"action":"sleep"}))?,
        Command::Rotate { name, degrees } => {
            ensure!(
                matches!(degrees, 0 | 90 | 180 | 270),
                "expected 0, 90, 180 or 270 degrees"
            );
            action(&name, json!({"action":"rotate","rotation":degrees}))?
        }
        Command::ResetRotation { name } => action(&name, json!({"action":"reset-rotation"}))?,
        Command::Upload {
            name,
            file,
            filename,
        } => {
            let filename = filename
                .as_deref()
                .or_else(|| file.file_name()?.to_str())
                .context("supply a destination filename using --name")?;
            let mime = media_type(filename)?;
            ensure!(
                file.symlink_metadata()?.is_file(),
                "media must be a regular file"
            );
            let input = tokio::fs::File::open(&file).await?;
            let size = input.metadata().await?.len();
            ensure!(
                (1..=512 * 1024 * 1024).contains(&size),
                "media must be nonempty and at most 512 MiB"
            );
            request(Method::POST, &[&name, "media", filename])?
                .timeout(Duration::from_secs(900))
                .header(reqwest::header::CONTENT_TYPE, mime)
                .header(reqwest::header::CONTENT_LENGTH, size)
                .body(reqwest::Body::from(input))
        }
        Command::Screen { name, out } => {
            return capture(request(Method::GET, &[&name, "screen"])?, out, "image/png").await;
        }
        Command::Ui { name, out } => {
            return capture(
                request(Method::GET, &[&name, "ui"])?,
                out,
                "application/xml",
            )
            .await;
        }
        Command::Record {
            name,
            seconds,
            bitrate_mbps,
            out,
        } => {
            let req = request(Method::POST, &[&name, "record"])?
                .timeout(Duration::from_secs(180))
                .json(&json!({"seconds":seconds,"bitrate_mbps":bitrate_mbps}));
            return capture(req, out, "video/mp4").await;
        }
    };
    let response = check_response(req.send().await?).await?;
    let result = if response.status() == reqwest::StatusCode::NO_CONTENT {
        json!({"ok":true})
    } else {
        response.json().await?
    };
    print_json(&result, cli.json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn typed_controls() {
        Cli::command().debug_assert();
        for args in [
            vec!["lease", "demo", "--seconds", "901"],
            vec!["key", "demo", "arbitrary-key"],
            vec!["record", "demo", "--out", "video.mp4", "--seconds", "91"],
            vec![
                "record",
                "demo",
                "--out",
                "video.mp4",
                "--bitrate-mbps",
                "0",
            ],
            vec!["text", "demo", "argument"],
            vec!["swipe", "demo", "1", "2", "3", "4", "--duration-ms", "0"],
        ] {
            assert!(Cli::try_parse_from(std::iter::once("atlas phone").chain(args)).is_err());
        }
    }

    #[test]
    fn stdin_is_bounded_and_preserves_spaces() {
        assert!(input(" a B_0! ".as_bytes()).is_err());
        assert_eq!(input(" a B_0 \r\n".as_bytes()).unwrap(), " a B_0 ");
        assert!(input(("a".repeat(256) + "\r\n").as_bytes()).is_ok());
        assert!(input("a".repeat(257).as_bytes()).is_err());
        for text in ["", "\n", "a\nb", "a%sb"] {
            assert!(input(text.as_bytes()).is_err());
        }
    }
}
