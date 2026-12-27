//! Pack only visible regular files from an explicit project directory. Stream
//! through a bounded pipe so a large upload needs no extra disk space.
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::{env, fs};

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use reqwest::Body;
use tokio_util::io::{ReaderStream, SyncIoBridge};

fn exclude(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with('.')
        || matches!(
            n.as_str(),
            "target"
                | "node_modules"
                | "__pycache__"
                | "venv"
                | "credentials"
                | "credentials.json"
                | "secrets"
                | "id_rsa"
                | "id_ed25519"
                | "id_ecdsa"
                | "id_dsa"
        )
        || ["key", "pem", "pfx", "p12", "jks", "keystore", "env", "pyc"]
            .iter()
            .any(|s| n.ends_with(&format!(".{s}")))
        || n.starts_with("secrets.")
        || n.starts_with("credentials.")
}

fn collect(root: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(root.join(rel))? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().context("project filenames must be UTF-8")?;
        if exclude(name) {
            continue;
        }
        let path = rel.join(name);
        let ty = entry.file_type()?;
        if ty.is_dir() {
            collect(root, &path, out)?;
        } else if ty.is_file() {
            out.push(path);
        } else {
            bail!(
                "project contains a link or special file: {}",
                path.display()
            );
        }
    }
    Ok(())
}

pub(super) fn preview(path: &Path) -> Result<Vec<PathBuf>> {
    let root = path
        .canonicalize()
        .with_context(|| format!("cannot open {}", path.display()))?;
    if root.is_file() {
        let name = root
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid archive name")?;
        ensure!(
            [".tar", ".tar.gz", ".tgz"]
                .iter()
                .any(|suffix| name.ends_with(suffix)),
            "expected a project folder or .tar, .tar.gz or .tgz file"
        );
        return Ok(vec![root]);
    }
    ensure!(
        root.is_dir() && root.parent().is_some(),
        "choose a project folder"
    );
    if let Some(home) = env::var_os("HOME").and_then(|h| PathBuf::from(h).canonicalize().ok()) {
        ensure!(
            root != home && !root.starts_with(home.join(".config")),
            "select a dedicated project folder"
        );
    }
    let mut files = vec![];
    collect(&root, Path::new(""), &mut files)?;
    ensure!(!files.is_empty(), "no project files found");
    files.sort_unstable();
    Ok(files)
}

fn pack(root: &Path, files: Vec<PathBuf>, writer: impl Write) -> io::Result<()> {
    let mut archive = tar::Builder::new(writer);
    for rel in files {
        let path = root.join(&rel);
        if !path.symlink_metadata()?.is_file() || !path.canonicalize()?.starts_with(root) {
            return Err(io::Error::other("project changed during upload"));
        }
        let mut file = fs::File::open(&path)?;
        let metadata = file.metadata()?;
        let mut header = tar::Header::new_gnu();
        header.set_mode(if metadata.permissions().mode() & 0o111 == 0 {
            0o644
        } else {
            0o755
        });
        header.set_size(metadata.len());
        header.set_cksum();
        archive.append_data(&mut header, rel, &mut file)?;
        if file.metadata()?.len() != metadata.len() {
            return Err(io::Error::other("project file size changed during upload"));
        }
    }
    archive.finish()
}

pub(super) async fn upload(path: &Path) -> Result<Body> {
    let root = tokio::fs::canonicalize(path).await?;
    let files = preview(&root)?;
    if root.is_file() {
        return Ok(Body::from(tokio::fs::File::open(root).await?));
    }
    let (reader, writer) = tokio::io::duplex(1024 * 1024);
    let task = tokio::task::spawn_blocking(move || pack(&root, files, SyncIoBridge::new(writer)));
    // A failed producer must abort the HTTP body, never submit a truncated tar.
    let finish = stream::once(async move {
        task.await.map_err(io::Error::other)??;
        Ok::<Bytes, io::Error>(Bytes::new())
    });
    Ok(Body::wrap_stream(
        ReaderStream::with_capacity(reader, 128 * 1024).chain(finish),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn credentials_and_caches_are_excluded() {
        for n in [
            ".git",
            ".env.local",
            "secrets.json",
            "credentials.json",
            "key.pem",
            "id_ed25519",
            "target",
            "node_modules",
        ] {
            assert!(exclude(n));
        }
        for n in [
            "scene.blend",
            "model.glb",
            "render.py",
            "package.json",
            "keyframes.json",
        ] {
            assert!(!exclude(n));
        }
    }
}
