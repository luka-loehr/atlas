//! Searchable text of drive files: plain text as is, PDFs through pdftotext,
//! Office documents by stripping the XML inside the container. Everything
//! else stores '' so it is not looked at again.

use std::io::Read;
use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;

use anyhow::{Context, Result};
use regex::Regex;

use crate::{AppState, util};

/// Characters kept per file: plenty for search, small enough for a row.
const CAP: usize = 200_000;
/// Office members larger than this once decompressed are skipped: a crafted
/// document can hide gigabytes behind a few kilobytes.
const MAX_MEMBER: u64 = 50 << 20;

const TEXT_EXTS: &[&str] = &[
    "txt", "md", "csv", "log", "json", "xml", "html", "htm", "js", "ts", "py", "swift", "rs", "c",
    "cpp", "h", "sh", "yml", "yaml", "toml", "ini", "tex", "srt", "vtt",
];

static TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

fn is_extractable(name: &str) -> bool {
    let ext = util::lower_ext(name);
    TEXT_EXTS.contains(&ext.as_str()) || matches!(ext.as_str(), "pdf" | "docx" | "pptx" | "xlsx")
}

/// Validates the stored blob hash before deciding whether the file needs
/// blocking text extraction, so malformed hashes are never silently accepted
/// on non-extractable extensions.
fn should_extract(name: &str, hash: &str) -> Result<bool> {
    anyhow::ensure!(util::is_content_id(hash), "malformed blob hash");
    Ok(is_extractable(name))
}

pub async fn run(app: &AppState, file_id: &str) -> Result<()> {
    let id: i64 = file_id.parse().context("drive_text owner is a file id")?;
    let c = app.pool.get().await?;
    let Some(row) = c
        .query_opt("SELECT name, hash FROM drive_files WHERE id = $1", &[&id])
        .await?
    else {
        return Ok(()); // deleted in the meantime
    };
    let (name, hash): (String, String) = (row.get(0), row.get(1));
    if !should_extract(&name, &hash)? {
        c.execute(
            "UPDATE drive_files SET text = '' WHERE id = $1 AND hash = $2",
            &[&id, &hash],
        )
        .await?;
        return Ok(());
    }
    drop(c);

    let blob = app.cfg.blobs_dir().join(&hash);
    let text = tokio::task::spawn_blocking(move || {
        let raw = extract(&blob, &name).unwrap_or_default();
        let collapsed = SPACES.replace_all(&raw, " ");
        collapsed.trim().chars().take(CAP).collect::<String>()
    })
    .await?;

    let c = app.pool.get().await?;
    c.execute(
        "UPDATE drive_files SET text = $2 WHERE id = $1 AND hash = $3",
        &[&id, &text, &hash],
    )
    .await?;
    Ok(())
}

fn extract(path: &Path, name: &str) -> Result<String> {
    let ext = util::lower_ext(name);
    Ok(match ext.as_str() {
        e if TEXT_EXTS.contains(&e) => {
            let mut buf = Vec::new();
            std::fs::File::open(path)?
                .take((CAP * 4) as u64)
                .read_to_end(&mut buf)?;
            String::from_utf8_lossy(&buf).into_owned()
        }
        "pdf" => {
            let out = atlas_core::process::output(
                Command::new("pdftotext").arg(path).arg("-"),
                std::time::Duration::from_secs(300),
            )?;
            String::from_utf8_lossy(&out.stdout).into_owned()
        }
        "docx" => office(path, |member| member == "word/document.xml")?,
        "pptx" => office(path, |member| {
            member.starts_with("ppt/slides/slide") && member.ends_with(".xml")
        })?,
        "xlsx" => office(path, |member| member == "xl/sharedStrings.xml")?,
        _ => String::new(),
    })
}

/// The text of the matching XML members, tags replaced by spaces so words
/// from adjacent runs do not glue together.
fn office(path: &Path, wanted: impl Fn(&str) -> bool) -> Result<String> {
    let mut archive = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    // a name that decodes neither as UTF-8 nor as CP437 cannot be a wanted member
    let mut members: Vec<String> = archive
        .file_names()
        .filter_map(Result::ok)
        .filter(|n| wanted(n))
        .map(|n| n.into_owned())
        .collect();
    members.sort();
    let mut out = String::new();
    for member in members {
        let mut entry = archive.by_name(&member)?;
        if entry.size() > MAX_MEMBER {
            continue;
        }
        let mut xml = String::new();
        entry.read_to_string(&mut xml)?;
        out.push_str(&TAGS.replace_all(&xml, " "));
        out.push(' ');
        if out.len() > CAP * 4 {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    /// An Office-style container with the given members.
    fn container(members: &[(&str, &str)]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(util::temp_name("drive-text-test"));
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        for (name, body) in members {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        path
    }

    #[test]
    fn office_text_comes_from_the_wanted_members_only() {
        let docx = container(&[
            ("[Content_Types].xml", "<Types>ignored</Types>"),
            (
                "word/document.xml",
                "<w:p><w:r><w:t>Hello</w:t></w:r><w:r><w:t>Atlas</w:t></w:r></w:p>",
            ),
            ("word/styles.xml", "<w:styles>not text</w:styles>"),
        ]);
        let text = extract(&docx, "Letter.DOCX").unwrap();
        std::fs::remove_file(&docx).unwrap();
        assert_eq!(SPACES.replace_all(&text, " ").trim(), "Hello Atlas");

        let pptx = container(&[
            ("ppt/slides/slide2.xml", "<a:t>second</a:t>"),
            ("ppt/slides/slide1.xml", "<a:t>first</a:t>"),
            ("ppt/notesSlides/notesSlide1.xml", "<a:t>notes</a:t>"),
        ]);
        let text = extract(&pptx, "deck.pptx").unwrap();
        std::fs::remove_file(&pptx).unwrap();
        assert_eq!(SPACES.replace_all(&text, " ").trim(), "first second");
    }

    #[test]
    fn extractable_extension_filter_matches_supported_formats() {
        for ext in TEXT_EXTS
            .iter()
            .copied()
            .chain(["pdf", "docx", "pptx", "xlsx"])
        {
            assert!(is_extractable(&format!("file.{ext}")), "lower .{ext}");
            assert!(
                is_extractable(&format!("FILE.{}", ext.to_ascii_uppercase())),
                "upper .{ext}"
            );
        }
        for name in [
            "archive.zip",
            "clip.MP4",
            "photo.jpg",
            "image.PNG",
            "audio.m4a",
            "vector.svg",
            "README",
            "trailing.",
        ] {
            assert!(!is_extractable(name), "expected non-extractable: {name}");
        }
    }

    #[test]
    fn malformed_hash_is_rejected_before_non_extractable_short_circuit() {
        let valid_hash = "a".repeat(64);
        assert!(!should_extract("archive.zip", &valid_hash).unwrap());
        assert!(should_extract("notes.MD", &valid_hash).unwrap());
        assert!(should_extract("report.pdf", &valid_hash).unwrap());

        for bad_hash in ["", "not-a-hash", "../etc/passwd", &"A".repeat(64)] {
            let err = should_extract("archive.zip", bad_hash).unwrap_err();
            assert!(
                err.to_string().contains("malformed blob hash"),
                "unexpected error for {bad_hash:?}: {err}"
            );
        }
    }
}
