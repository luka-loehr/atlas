//! Only these fixed Android operations are reachable from the API. ADB joins
//! remote arguments as shell words, so validate before constructing any argv.
use crate::{
    Device,
    api::{Error, Result},
};
use axum::http::StatusCode;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Action {
    Tap {
        x: u16,
        y: u16,
    },
    Swipe {
        x: u16,
        y: u16,
        x2: u16,
        y2: u16,
        #[serde(default = "swipe_ms")]
        duration_ms: u16,
    },
    Key {
        key: String,
    },
    Text {
        text: String,
    },
    Launch {
        package: String,
    },
    Open {
        package: String,
        url: String,
    },
    Share {
        package: String,
        uri: String,
    },
    Stop {
        package: String,
    },
    Paste {},
    Wake {},
    Sleep {},
    Rotate {
        rotation: u16,
    },
    ResetRotation {},
}

fn swipe_ms() -> u16 {
    300
}

fn coordinate(n: u16) -> Result<String> {
    if n > 16383 {
        return Err(Error::invalid("coordinates must be 0..16383"));
    }
    Ok(n.to_string())
}

fn keycode(key: &str) -> Result<&'static str> {
    Ok(match key.to_ascii_lowercase().as_str() {
        "paste" => "KEYCODE_PASTE",
        "home" => "KEYCODE_HOME",
        "back" => "KEYCODE_BACK",
        "enter" => "KEYCODE_ENTER",
        "recent" => "KEYCODE_APP_SWITCH",
        "tab" => "KEYCODE_TAB",
        "escape" => "KEYCODE_ESCAPE",
        "space" => "KEYCODE_SPACE",
        "delete" => "KEYCODE_DEL",
        "up" => "KEYCODE_DPAD_UP",
        "down" => "KEYCODE_DPAD_DOWN",
        "left" => "KEYCODE_DPAD_LEFT",
        "right" => "KEYCODE_DPAD_RIGHT",
        "center" => "KEYCODE_DPAD_CENTER",
        "menu" => "KEYCODE_MENU",
        "volume-up" => "KEYCODE_VOLUME_UP",
        "volume-down" => "KEYCODE_VOLUME_DOWN",
        "volume-mute" => "KEYCODE_VOLUME_MUTE",
        _ => return Err(Error::invalid("unsupported key")),
    })
}

pub struct Command {
    pub args: Vec<String>,
    pub launch: bool,
    pub check_package: Option<String>,
    pub share: Option<String>,
}

fn words<const N: usize>(items: [&str; N]) -> Vec<String> {
    items.into_iter().map(String::from).collect()
}

fn https(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let domain = rest.split(['/', '?']).next().unwrap_or_default();
    url.len() <= 2048
        && domain.len() <= 253
        && domain.contains('.')
        && domain.split('.').all(|s| {
            !s.is_empty()
                && s.len() <= 63
                && !s.starts_with('-')
                && !s.ends_with('-')
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && domain
            .rsplit('.')
            .next()
            .is_some_and(|s| s.bytes().any(|b| b.is_ascii_alphabetic()))
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~:/,+=@?-".contains(&b))
}

impl Action {
    pub fn command(self, d: &Device) -> Result<Command> {
        let check_package = match &self {
            Self::Open { package, .. }
            | Self::Launch { package }
            | Self::Stop { package }
            | Self::Share { package, .. } => {
                if !d.packages.contains(package) || !crate::package(package) {
                    return Err(Error(StatusCode::FORBIDDEN, "application is not allowed"));
                }
                Some(package.clone())
            }
            _ => None,
        };
        let mut share = None;
        let launch = matches!(self, Self::Launch { .. });
        let args = match self {
            Self::Tap { x, y } => {
                vec!["input".into(), "tap".into(), coordinate(x)?, coordinate(y)?]
            }
            Self::Swipe {
                x,
                y,
                x2,
                y2,
                duration_ms,
            } => {
                if !(1..=10000).contains(&duration_ms) {
                    return Err(Error::invalid("duration_ms must be 1..10000"));
                }
                vec![
                    "input".into(),
                    "swipe".into(),
                    coordinate(x)?,
                    coordinate(y)?,
                    coordinate(x2)?,
                    coordinate(y2)?,
                    duration_ms.to_string(),
                ]
            }
            Self::Key { key } => words(["input", "keyevent", keycode(&key)?]),
            Self::Text { text } => {
                if !(1..=256).contains(&text.len())
                    || !text
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b" .,_@:+-/=".contains(&b))
                {
                    return Err(Error::invalid(
                        "text requires 1..256 simple ASCII characters",
                    ));
                }
                vec!["input".into(), "text".into(), text.replace(' ', "%s")]
            }
            Self::Open { package, url } => {
                if !https(&url) {
                    return Err(Error::invalid("expected a simple HTTPS URL"));
                }
                // Keep query delimiters literal in the device shell.
                words([
                    "am",
                    "start",
                    "--user",
                    "current",
                    "-a",
                    "android.intent.action.VIEW",
                    "-d",
                    &format!("'{url}'"),
                    "-p",
                    &package,
                ])
            }
            Self::Share { package, uri } => {
                crate::media::parse_uri(&uri)?;
                share = Some(uri.clone());
                words([
                    "am",
                    "start",
                    "--user",
                    "current",
                    "-a",
                    "android.intent.action.SEND",
                    "--grant-read-uri-permission",
                    "--eu",
                    "android.intent.extra.STREAM",
                    &uri,
                    "-p",
                    &package,
                ])
            }
            Self::Launch { .. } => words([
                "am",
                "start",
                "--user",
                "current",
                "-a",
                "android.intent.action.MAIN",
                "-c",
                "android.intent.category.LAUNCHER",
            ]),
            Self::Stop { package } => words(["am", "force-stop", "--user", "current", &package]),
            Self::Paste {} => words(["input", "keyevent", "KEYCODE_PASTE"]),
            Self::Wake {} => words(["input", "keyevent", "KEYCODE_WAKEUP"]),
            Self::Sleep {} => words(["input", "keyevent", "KEYCODE_SLEEP"]),
            Self::Rotate { rotation } => {
                if !matches!(rotation, 0 | 90 | 180 | 270) {
                    return Err(Error::invalid("rotation must be 0, 90, 180 or 270"));
                }
                words(["wm", "user-rotation", "lock", &(rotation / 90).to_string()])
            }
            Self::ResetRotation {} => words(["wm", "user-rotation", "free"]),
        };
        Ok(Command {
            args,
            check_package,
            launch,
            share,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recording {
    #[serde(default = "record_length")]
    pub seconds: u64,
    #[serde(default = "record_rate")]
    pub bitrate_mbps: u64,
}
fn record_length() -> u64 {
    10
}
fn record_rate() -> u64 {
    8
}
impl Recording {
    pub fn validate(&self) -> Result<()> {
        if !(1..=90).contains(&self.seconds) || !(1..=16).contains(&self.bitrate_mbps) {
            return Err(Error::invalid(
                "seconds must be 1..90 and bitrate_mbps 1..16",
            ));
        }
        Ok(())
    }
}
