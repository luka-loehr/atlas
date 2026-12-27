//! Media only. No caller-supplied directories, arbitrary files or shell words.
use crate::{
    adb::{self, Adb, FAILED},
    api::{Error, Result},
};
use axum::{body::Body, http::StatusCode};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    fs::File,
    io::AsyncWriteExt,
    time::{sleep, timeout},
};

const MAX_MEDIA: u64 = 512 * 1024 * 1024;
const VIDEO: &str = "content://media/external/video/media";
const IMAGES: &str = "content://media/external/images/media";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Mp4,
    Jpeg,
    Png,
    Webp,
}

impl Kind {
    pub fn from_name(name: &str) -> Result<Self> {
        let invalid = || Error::invalid("expected a simple MP4, JPG, JPEG, PNG or WebP filename");
        let (stem, ext) = name.rsplit_once('.').ok_or_else(invalid)?;
        if !(1..=96).contains(&stem.len())
            || !stem
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        {
            return Err(invalid());
        }
        Ok(match ext.to_ascii_lowercase().as_str() {
            "mp4" => Self::Mp4,
            "jpg" | "jpeg" => Self::Jpeg,
            "png" => Self::Png,
            "webp" => Self::Webp,
            _ => return Err(invalid()),
        })
    }

    fn accepts(self, b: &[u8; 12]) -> bool {
        match self {
            Self::Mp4 => {
                &b[4..8] == b"ftyp"
                    && (b[8..].starts_with(b"iso")
                        || matches!(
                            &b[8..],
                            b"mp41" | b"mp42" | b"avc1" | b"M4V " | b"MSNV" | b"dash" | b"hvc1"
                        ))
            }
            Self::Jpeg => b.starts_with(b"\xff\xd8\xff"),
            Self::Png => b.starts_with(b"\x89PNG\r\n\x1a\n"),
            Self::Webp => b.starts_with(b"RIFF") && &b[8..12] == b"WEBP",
        }
    }

    fn root(self) -> &'static str {
        if self == Self::Mp4 {
            "Movies/Atlas"
        } else {
            "Pictures/Atlas"
        }
    }

    fn collection(self) -> &'static str {
        if self == Self::Mp4 { VIDEO } else { IMAGES }
    }

    pub fn mime(self) -> &'static str {
        match self {
            Self::Mp4 => "video/mp4",
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }
}

pub async fn receive(body: Body, kind: Kind) -> Result<(File, u64)> {
    timeout(Duration::from_secs(180), async {
        let mut bytes = 0;
        let mut file = adb::temporary()?;
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| Error::invalid("media transfer failed"))?;
            bytes += chunk.len() as u64;
            if bytes > MAX_MEDIA {
                return Err(Error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "media exceeds 512 MiB",
                ));
            }
            file.write_all(&chunk).await.map_err(|_| FAILED)?;
        }
        if !kind.accepts(&adb::header(&mut file).await?) {
            return Err(Error::invalid("media header does not match extension"));
        }
        Ok((file, bytes))
    })
    .await
    .map_err(|_| Error(StatusCode::REQUEST_TIMEOUT, "media transfer timed out"))?
}

fn numeric(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

pub fn parse_uri(uri: &str) -> Result<(&str, &str)> {
    let bad = || Error::invalid("use the media URI returned by upload");
    let (base, id) = uri.rsplit_once('/').ok_or_else(bad)?;
    if !matches!(base, VIDEO | IMAGES) || !numeric(id) || id.len() > 19 || id.starts_with('0') {
        return Err(bad());
    }
    Ok((base, id))
}

// Only an exact MediaStore row for a generated Atlas path can be shared.
// A valid numeric content URI alone does not grant access to the camera roll.
fn row(output: &str) -> Option<(&str, &str, Kind)> {
    let mut lines = output.lines();
    let line = lines.next()?;
    if lines.next().is_some() {
        return None;
    }
    let (id, path) = line.strip_prefix("Row: 0 _id=")?.split_once(", _data=")?;
    if !numeric(id) {
        return None;
    }
    let relative = if let Some(s) = path.strip_prefix("/storage/emulated/") {
        let (user, sub) = s.split_once('/')?;
        if !numeric(user) {
            return None;
        }
        sub
    } else {
        path.strip_prefix("/sdcard/")?
    };
    let (folder, name) = relative.rsplit_once('/')?;
    let (prefix, filename) = name.split_once('_')?;
    if prefix.len() != 32 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let kind = Kind::from_name(filename).ok()?;
    if folder != kind.root() {
        return None;
    }
    Some((id, name, kind))
}

pub async fn shared_kind(adb: &Adb, transport: adb::Target<'_>, uri: &str) -> Result<Kind> {
    let (base, id) = parse_uri(uri)?;
    let listing = adb
        .shell(
            transport,
            &[
                "content",
                "query",
                "--uri",
                uri,
                "--projection",
                "_id:_data",
            ],
            8,
        )
        .await?;
    let output = String::from_utf8_lossy(&listing);
    row(&output)
        .filter(|(found, _, kind)| *found == id && kind.collection() == base)
        .map(|(_, _, kind)| kind)
        .ok_or(Error(
            StatusCode::FORBIDDEN,
            "only Atlas media can be shared",
        ))
}

async fn scan(
    adb: &Adb,
    transport: adb::Target<'_>,
    kind: Kind,
    name: &str,
    path: &str,
) -> Result<String> {
    adb.shell(
        transport,
        &[
            "am",
            "broadcast",
            "-a",
            "android.intent.action.MEDIA_SCANNER_SCAN_FILE",
            "-d",
            &format!("file://{path}"),
        ],
        12,
    )
    .await?;
    let collection = kind.collection();
    // Name is generated from a random prefix and a strictly validated filename.
    let filter = format!("\"_display_name='{name}'\"");
    for _ in 0..10 {
        let data = adb
            .shell(
                transport,
                &[
                    "content",
                    "query",
                    "--uri",
                    collection,
                    "--projection",
                    "_id:_data",
                    "--where",
                    &filter,
                ],
                5,
            )
            .await?;
        if let Some((id, found, stored)) = row(&String::from_utf8_lossy(&data))
            && found == name
            && stored == kind
        {
            return Ok(format!("{collection}/{id}"));
        }
        sleep(Duration::from_millis(300)).await;
    }
    Err(Error(
        StatusCode::BAD_GATEWAY,
        "media copied but MediaStore lookup failed",
    ))
}

pub async fn publish(
    adb: &Adb,
    transport: adb::Target<'_>,
    kind: Kind,
    filename: &str,
    file: File,
    n: u64,
) -> Result<Value> {
    let id = rand::random::<u128>();
    let name = format!("{id:032x}_{filename}");
    let directory = format!("/sdcard/{}", kind.root());
    let path = format!("{directory}/{name}");
    let staging = format!("{directory}/.upload-{id:032x}");
    let tmp = format!("{staging}/item");
    adb.shell(transport, &["mkdir", "-p", &directory], 10)
        .await?;
    // The staging directory must be new. mv -n never replaces a prior file.
    adb.shell(transport, &["mkdir", &staging], 10).await?;
    let result = async {
        adb.send(transport, file, &tmp).await?;
        let stat = adb.shell(transport, &["stat", "-c", "%s", &tmp], 5).await?;
        if String::from_utf8_lossy(&stat).trim() != n.to_string() {
            return Err(FAILED);
        }
        adb.shell(transport, &["mv", "-n", &tmp, &path], 10).await?;
        // A no-clobber skip leaves item in place, so rmdir must also succeed.
        adb.shell(transport, &["rmdir", &staging], 5).await?;
        Ok(())
    }
    .await;
    if let Err(e) = result {
        let _ = adb.shell(transport, &["rm", "-f", &tmp], 5).await;
        let _ = adb.shell(transport, &["rmdir", &staging], 5).await;
        return Err(e);
    }
    let uri = scan(adb, transport, kind, &name, &path).await?;
    Ok(json!({"path":path,"bytes":n,"uri":uri}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restrict_media_rows() {
        let line = "Row: 0 _id=42, _data=/storage/emulated/0/Movies/Atlas/1234567890abcdef1234567890abcdef_clip.mp4";
        assert_eq!(row(line).unwrap().2, Kind::Mp4);
        for bad in [
            line.replace("Movies/Atlas", "DCIM/Camera"),
            line.replace("_clip", "_/clip"),
            line.replace("clip.mp4", "clip.jpg"),
            line.replace("emulated/0", "emulated/.."),
        ] {
            assert!(row(&bad).is_none());
        }
    }
}
