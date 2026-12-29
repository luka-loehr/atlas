use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const KINDS: [&str; 8] = [
    "blender", "ffmpeg", "native", "python", "node", "remotion", "shell", "browser",
];
pub const GIB: u64 = 1 << 30;
pub const MAX_UPLOAD: u64 = 12 * GIB;
pub fn worker_uid() -> u32 {
    65532
}
pub type Queue = BTreeMap<String, Job>;

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(s, "{b:02x}").unwrap();
    }
    s
}
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
pub fn valid_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|c| c.is_ascii_hexdigit())
}
pub fn relative(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 1024
        && !s.contains('\\')
        && !s.chars().any(char::is_control)
        && Path::new(s)
            .components()
            .all(|v| matches!(v, Component::Normal(_)))
        && !s.contains("//")
        && !s.ends_with('/')
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Artifact {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Job {
    pub id: String,
    pub owner: String,
    pub kind: String,
    pub status: String,
    pub workers: u64,
    pub created_at: u64,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    pub timeout_secs: u64,
    pub vram_mib: u64,
    pub input_bytes: u64,
    pub input_sha256: String,
    pub progress: Option<String>,
    #[serde(default)]
    pub structured_progress: Option<crate::progress::Progress>,
    #[serde(default)]
    pub progress_updated_at: Option<u64>,
    #[serde(default)]
    pub(crate) progress_seq: Option<u64>,
    pub error: Option<String>,
    pub outputs: Vec<Artifact>,
    pub resume_from: Option<String>,
    #[serde(default = "worker_uid")]
    pub uid: u32,
    pub key_hash: Option<String>,
    pub request_hash: String,
    #[serde(default)]
    pub max_gpu_pct: u64,
    #[serde(default)]
    pub max_gpu_memory_mib: u64,
}
fn number(v: &Value, k: &str, default: u64, min: u64, max: u64) -> Result<u64> {
    let n = match v.get(k) {
        None => default,
        Some(val) => val.as_u64().context("expected a positive integer")?,
    };
    ensure!((min..=max).contains(&n), "{k} must be in {min}..={max}");
    Ok(n)
}
impl Job {
    pub fn create(
        id: String,
        owner: String,
        v: &Value,
        key_hash: Option<String>,
        vram: u64,
    ) -> Result<Self> {
        let kind = v["kind"].as_str().context("kind required")?;
        ensure!(KINDS.contains(&kind), "unsupported kind");
        let entry = v
            .get("entry")
            .map(|x| x.as_str().context("entry must be a string"))
            .transpose()?
            .unwrap_or("");
        ensure!(
            relative(entry) || (kind == "ffmpeg" && entry.is_empty()),
            "invalid entry"
        );
        if let Some(output) = v.get("output") {
            ensure!(output.as_str().is_some_and(relative), "invalid output")
        }
        if let Some(args) = v.get("args") {
            ensure!(
                args.as_array()
                    .is_some_and(|a| a.iter().all(Value::is_string)),
                "args must be strings"
            )
        }
        if let Some(codec) = v.get("codec") {
            ensure!(
                matches!(
                    codec.as_str(),
                    Some("h264_nvenc" | "av1_nvenc" | "hevc_nvenc" | "libx264" | "png")
                ),
                "unknown codec"
            )
        }
        let first = number(v, "start", 1, 0, 1_000_000)?;
        let last = number(v, "end", first, first, 1_000_000)?;
        ensure!(last - first < 100_000, "too many frames");
        let width = number(v, "width", 1920, 1, 16384)?;
        let height = number(v, "height", 1080, 1, 16384)?;
        number(v, "fps", 30, 1, 240)?;
        number(v, "samples", 48, 1, 65536)?;
        let timeout_secs = number(v, "timeout_secs", 7200, 10, 86400)?;
        let resume_from = v
            .get("resume_from")
            .map(|r| {
                r.as_str()
                    .filter(|s| valid_id(s))
                    .map(String::from)
                    .context("invalid resume_from")
            })
            .transpose()?;
        for key in ["keep_frames", "hw_decode"] {
            if let Some(value) = v.get(key) {
                ensure!(value.is_boolean(), "{key} must be a boolean");
            }
        }
        let auto = if kind == "blender" && entry.ends_with(".blend") {
            let movie = v["codec"] != "png";
            if !movie || v["keep_frames"] == true || resume_from.is_some() {
                ensure!(
                    last - first + u64::from(movie) < 20_000,
                    "too many retained frames"
                );
            }
            ensure!(
                !movie || (width.is_multiple_of(2) && height.is_multiple_of(2)),
                "video needs even dimensions"
            );
            // Beyond two workers on a single midrange GPU, simultaneous scene
            // setup and VRAM use can cost more than the extra overlap saves.
            (last - first + 1).min(if width * height > 3_000_000 || vram < 4800 {
                1
            } else {
                2
            })
        } else {
            1
        };
        let workers = number(v, "workers", auto, 1, 8)?;
        let estimate = match kind {
            "ffmpeg" => {
                if width * height > 3_000_000 {
                    1536
                } else {
                    768
                }
            }
            "blender" => {
                (if width * height > 3_000_000 {
                    4200
                } else {
                    2400
                }) * workers
            }
            "browser" | "remotion" => 2200 * workers,
            _ => 4096 * workers,
        };
        let vram_mib = number(v, "vram_mib", estimate.min(vram), 256, vram)?;
        Ok(Job {
            id,
            owner,
            kind: kind.into(),
            status: "queued".into(),
            workers,
            created_at: now(),
            started_at: None,
            finished_at: None,
            timeout_secs,
            vram_mib,
            input_bytes: 0,
            input_sha256: String::new(),
            progress: None,
            structured_progress: None,
            progress_updated_at: None,
            progress_seq: None,
            error: None,
            outputs: vec![],
            resume_from,
            uid: worker_uid(),
            key_hash,
            request_hash: String::new(),
            max_gpu_pct: 0,
            max_gpu_memory_mib: 0,
        })
    }
    // Keep on-disk fields private by default. A list response should never
    // serialize up to 20,000 artifacts per job just to replace them with [].
    fn view(&self, outputs: &[Artifact]) -> Value {
        serde_json::json!({
            "id": self.id, "owner": self.owner, "kind": self.kind,
            "status": self.status, "workers": self.workers,
            "created_at": self.created_at, "started_at": self.started_at,
            "finished_at": self.finished_at, "timeout_secs": self.timeout_secs,
            "vram_mib": self.vram_mib, "input_bytes": self.input_bytes,
            "input_sha256": self.input_sha256, "progress": self.progress,
            "structured_progress": self.structured_progress,
            "progress_updated_at": self.progress_updated_at,
            "error": self.error, "outputs": outputs, "resume_from": self.resume_from,
            "max_gpu_pct": self.max_gpu_pct, "max_gpu_memory_mib": self.max_gpu_memory_mib,
        })
    }
    pub fn public(&self) -> Value {
        self.view(&self.outputs)
    }
    pub fn summary(&self) -> Value {
        let mut v = self.view(&[]);
        v["file_count"] = self.outputs.len().into();
        v
    }
    pub fn terminal(&self) -> bool {
        matches!(self.status.as_str(), "cancelled" | "failed" | "succeeded")
    }
    pub fn dir(&self, root: &Path) -> PathBuf {
        root.join(&self.id)
    }
    pub fn save(&self, root: &Path) -> Result<()> {
        self.save_in(&self.dir(root))
    }
    pub fn save_in(&self, dir: &Path) -> Result<()> {
        let file = dir.join("state.next");
        fs::write(&file, serde_json::to_vec(self)?)?;
        File::open(&file)?.sync_all()?;
        fs::rename(file, dir.join("state.json"))?;
        File::open(dir)?.sync_all()?;
        Ok(())
    }
}
pub fn load(root: &Path) -> Result<Queue> {
    let mut q = Queue::new();
    for f in fs::read_dir(root)? {
        let e = f?;
        if !valid_id(&e.file_name().to_string_lossy()) {
            continue;
        }
        let meta = e.path().join("state.json");
        if !meta.exists() {
            continue;
        }
        let j: Job = serde_json::from_slice(&fs::read(meta)?)?;
        ensure!(
            e.file_name() == j.id.as_str() && valid_id(&j.id),
            "invalid job directory"
        );
        q.insert(j.id.clone(), j);
    }
    Ok(q)
}
pub fn outputs(dir: &Path) -> Result<Vec<Artifact>> {
    fn visit(
        root: &Path,
        dir: &Path,
        out: &mut Vec<Artifact>,
        depth: u8,
        buf: &mut [u8],
    ) -> Result<()> {
        ensure!(
            depth <= 24 && dir.symlink_metadata()?.is_dir(),
            "invalid output directory"
        );
        for e in fs::read_dir(dir)? {
            let e = e?;
            let ft = e.file_type()?;
            if ft.is_dir() {
                visit(root, &e.path(), out, depth + 1, buf)?;
                continue;
            }
            if !ft.is_file() {
                bail!("only regular files can be published")
            }
            let path = e
                .path()
                .strip_prefix(root)?
                .to_str()
                .context("non-UTF8 path")?
                .to_owned();
            ensure!(
                relative(&path) && out.len() < 20_000,
                "invalid path or too many outputs"
            );
            let mut file = File::open(e.path())?;
            let mut hasher = Sha256::new();
            let mut bytes = 0;
            loop {
                let n = file.read(buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                bytes += n as u64;
            }
            if bytes > 0 {
                out.push(Artifact {
                    path,
                    bytes,
                    sha256: hex(&hasher.finalize()),
                })
            }
        }
        Ok(())
    }
    let mut out = vec![];
    visit(dir, dir, &mut out, 0, &mut vec![0; 256 * 1024])?;
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

pub fn free_space(root: &Path) -> std::io::Result<u64> {
    let dir = std::ffi::CString::new(root.as_os_str().as_encoded_bytes())?;
    let mut out = std::mem::MaybeUninit::uninit();
    // SAFETY: dir is NUL terminated, statvfs initializes out on success.
    let r = unsafe { libc::statvfs(dir.as_ptr(), out.as_mut_ptr()) };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: statvfs returned success.
    let fs = unsafe { out.assume_init() };
    Ok((u128::from(fs.f_bavail) * u128::from(fs.f_frsize)) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn parse(s: Value) -> Result<Job> {
        Job::create("a".repeat(32), "client".into(), &s, None, 7600)
    }
    #[test]
    fn bounds() {
        for bad in [
            json!({"kind":"python","entry":"../foo"}),
            json!({"kind":"blender","entry":"f.blend","end":20000,"keep_frames":true}),
            json!({"kind":"blender","entry":"f.blend","width":1919}),
            json!({"kind":"blender","entry":"f.blend","keep_frames":"false"}),
            json!({"kind":"shell","entry":"/x"}),
            json!({"kind":"ffmpeg","workers":0}),
            json!({"kind":"blender","entry":"a.blend","start":0,"end":100000}),
            json!({"kind":"ffmpeg","vram_mib":8500}),
            json!({"kind":"ffmpeg","start":6,"end":2}),
            json!({"kind":"blender","entry":"a.blend","output":"../p"}),
        ] {
            assert!(parse(bad).is_err())
        }
        assert_eq!(
            parse(json!({"kind":"blender","entry":"a.blend","start":24,"end":29}))
                .unwrap()
                .workers,
            2
        );
        assert_eq!(
            parse(json!({"kind":"blender","entry":"a.blend","width":3840,"height":2160,"end":20}))
                .unwrap()
                .workers,
            1
        );
    }
    #[test]
    fn public_job() {
        let mut j = parse(json!({"kind":"blender","entry":"a.blend","start":0,"end":0})).unwrap();
        j.key_hash = Some("internal".into());
        assert!(j.public().get("key_hash").is_none());
        assert!(j.public().get("uid").is_none());
        j.outputs.push(Artifact {
            path: "image.png".into(),
            bytes: 1,
            sha256: "test".into(),
        });
        let mut expected = serde_json::to_value(&j).unwrap();
        for field in ["key_hash", "request_hash", "uid", "progress_seq"] {
            assert!(expected.as_object_mut().unwrap().remove(field).is_some());
        }
        assert_eq!(j.public(), expected);
        expected["file_count"] = json!(1);
        expected["outputs"] = json!([]);
        assert_eq!(j.summary(), expected);
    }
    #[test]
    fn manifest() {
        let root =
            std::env::temp_dir().join(format!("atlas-tests-{:032x}", rand::random::<u128>()));
        let j = parse(json!({"kind":"ffmpeg"})).unwrap();
        let dir = j.dir(&root);
        fs::create_dir_all(&dir).unwrap();
        j.save(&root).unwrap();
        assert_eq!(load(&root).unwrap()[&j.id].status, "queued");
        assert_eq!(outputs(&dir).unwrap().len(), 1);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&dir, dir.join("link")).unwrap();
            assert!(outputs(&dir).is_err());
        }
        fs::remove_dir_all(&root).unwrap();
    }
}
