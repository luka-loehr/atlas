//! Decoding any still the library holds, upright, as 8-bit RGB: what the
//! server makes thumbnails from and atlas-ml analyzes at full resolution.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use image::{DynamicImage, ImageDecoder, ImageReader, RgbImage};

/// Raw JPEG XL codestream signature (`FF 0A`).
const JXL_RAW_MAGIC: [u8; 2] = [0xFF, 0x0A];
/// ISO/IEC 18181-2 JPEG XL ISOBMFF container signature box.
const JXL_CONTAINER_MAGIC: [u8; 12] = [
    0x00, 0x00, 0x00, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A,
];
/// Wall-clock limit for a single JPEG XL decode via ffmpeg.
const JXL_DECODE_LIMIT: Duration = Duration::from_secs(60);
/// Upper bound on ISOBMFF boxes inspected while locating a JXL codestream header.
const MAX_JXL_BOXES: usize = 64;

/// Decoded pixels may not exceed this (default 500 MP): thumbnail jobs read
/// untrusted uploads, and a crafted few-KB PNG can declare gigapixels.
fn max_pixels() -> u64 {
    crate::env("ATLAS_MAX_IMAGE_PIXELS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(500_000_000)
}

pub struct Decoded {
    pub rgb: RgbImage,
    pub icc: Option<Vec<u8>>,
}

/// Decode any supported still image upright (EXIF orientation applied), as
/// 8-bit RGB with transparency flattened onto white.
pub fn decode(path: &Path) -> Result<Decoded> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if matches!(ext.as_str(), "heic" | "heif" | "avif") || is_heif(path) {
        return decode_heif(path);
    }
    if ext == "jxl" || is_jxl(path) {
        return decode_jxl(path);
    }
    decode_reader_with_limit(BufReader::new(std::fs::File::open(path)?), max_pixels())
}

fn decode_reader_with_limit<R: BufRead + Seek>(reader: R, limit: u64) -> Result<Decoded> {
    let mut reader = ImageReader::new(reader).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(limit.saturating_mul(4));
    reader.limits(limits);
    let mut decoder = reader
        .into_decoder()
        .context("unsupported or corrupt image")?;
    let (w, h) = decoder.dimensions();
    if u64::from(w) * u64::from(h) > limit {
        bail!("image is {w}x{h}, over the pixel limit");
    }
    let icc = decoder.icc_profile().ok().flatten();
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);
    Ok(Decoded {
        rgb: flatten(img),
        icc,
    })
}

/// Decode a JPEG/PNG frame held in memory (video poster frames from ffmpeg).
pub fn decode_bytes(bytes: &[u8]) -> Result<Decoded> {
    let img = image::load_from_memory(bytes).context("cannot decode frame")?;
    Ok(Decoded {
        rgb: flatten(img),
        icc: None,
    })
}

fn flatten(img: DynamicImage) -> RgbImage {
    if !img.color().has_alpha() {
        return img.into_rgb8();
    }
    let rgba = img.into_rgba8();
    let mut rgb = RgbImage::new(rgba.width(), rgba.height());
    for (dst, src) in rgb.pixels_mut().zip(rgba.pixels()) {
        let a = u32::from(src[3]);
        for c in 0..3 {
            dst[c] = ((u32::from(src[c]) * a + 255 * (255 - a)) / 255) as u8;
        }
    }
    rgb
}

/// HEIF containers are recognized by their `ftyp` box, whatever the name.
fn is_heif(path: &Path) -> bool {
    let mut head = [0u8; 12];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok()
        && &head[4..8] == b"ftyp"
        && matches!(
            &head[8..12],
            b"heic" | b"heix" | b"hevc" | b"mif1" | b"msf1" | b"avif" | b"heim" | b"heis"
        )
}

/// Reads up to `buf.len()` bytes from `r`, returning the byte count read.
fn read_prefix<R: Read>(r: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match r.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

/// JPEG XL stills are recognized by either their raw `FF 0A` codestream header
/// or their 12-byte ISOBMFF container signature, regardless of filename
/// extension (including `.bin`).
fn is_jxl(path: &Path) -> bool {
    let mut head = [0u8; 12];
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(n) = read_prefix(&mut f, &mut head) else {
        return false;
    };
    (n >= JXL_RAW_MAGIC.len() && head[..2] == JXL_RAW_MAGIC)
        || (n == JXL_CONTAINER_MAGIC.len() && head == JXL_CONTAINER_MAGIC)
}

/// Parses the ISO/IEC 18181-1 JPEG XL `SizeHeader` (bytes immediately
/// following the `FF 0A` codestream signature) to obtain `(width, height)`
/// without decoding pixel data.
fn parse_jxl_size_header(bytes: &[u8]) -> Result<(u32, u32)> {
    let take = bytes.len().min(16);
    let mut raw = [0u8; 16];
    raw[..take].copy_from_slice(&bytes[..take]);
    let bits = u128::from_le_bytes(raw);
    let avail = take * 8;
    let mut pos = 0usize;

    let mut read_bits = |n: usize| -> Result<u32> {
        if pos + n > avail {
            bail!("jxl: truncated size header");
        }
        let mask = (1u128 << n) - 1;
        let val = ((bits >> pos) & mask) as u32;
        pos += n;
        Ok(val)
    };

    let read_u32_dim = |read_bits: &mut dyn FnMut(usize) -> Result<u32>| -> Result<u32> {
        const WIDTHS: [usize; 4] = [9, 13, 18, 30];
        let sel = read_bits(2)? as usize;
        Ok(1 + read_bits(WIDTHS[sel])?)
    };

    let div8 = read_bits(1)? == 1;
    let height = if div8 {
        8 * (1 + read_bits(5)?)
    } else {
        read_u32_dim(&mut read_bits)?
    };
    let ratio = read_bits(3)?;
    let width = match ratio {
        0 => {
            if div8 {
                8 * (1 + read_bits(5)?)
            } else {
                read_u32_dim(&mut read_bits)?
            }
        }
        1 => height,
        2 => ((u64::from(height) * 12) / 10) as u32,
        3 => ((u64::from(height) * 4) / 3) as u32,
        4 => ((u64::from(height) * 3) / 2) as u32,
        5 => ((u64::from(height) * 16) / 9) as u32,
        6 => ((u64::from(height) * 5) / 4) as u32,
        7 => height.saturating_mul(2),
        _ => unreachable!(),
    };
    if width == 0 || height == 0 {
        bail!("jxl: invalid dimensions {width}x{height}");
    }
    Ok((width, height))
}

/// Reads `(width, height)` from either a raw `FF 0A` codestream or a JPEG XL
/// ISOBMFF container (`jxlc` / `jxlp` boxes) before spawning ffmpeg.
fn jxl_dimensions(path: &Path) -> Result<(u32, u32)> {
    let mut f = std::fs::File::open(path)?;
    let mut head = [0u8; 16];
    let n = read_prefix(&mut f, &mut head)?;
    if n >= JXL_RAW_MAGIC.len() && head[..2] == JXL_RAW_MAGIC {
        return parse_jxl_size_header(&head[2..n]);
    }
    if n < JXL_CONTAINER_MAGIC.len() || head[..12] != JXL_CONTAINER_MAGIC {
        bail!("not a JPEG XL image");
    }

    // Rewind to the first box after the 12-byte JXL signature box.
    f.seek(SeekFrom::Start(JXL_CONTAINER_MAGIC.len() as u64))?;
    // 2-byte FF 0A signature + up to 9 bytes (68 bits) for SizeHeader.
    const NEEDED_CODESTREAM_BYTES: usize = 16;
    let mut partial = Vec::with_capacity(NEEDED_CODESTREAM_BYTES);

    for _ in 0..MAX_JXL_BOXES {
        let mut box_hdr = [0u8; 8];
        let got = read_prefix(&mut f, &mut box_hdr)?;
        if got == 0 {
            break;
        }
        if got < 8 {
            bail!("jxl: truncated container box header");
        }
        let size32 = u32::from_be_bytes([box_hdr[0], box_hdr[1], box_hdr[2], box_hdr[3]]);
        let box_type = [box_hdr[4], box_hdr[5], box_hdr[6], box_hdr[7]];
        let payload_len: Option<u64> = match size32 {
            0 => None,
            1 => {
                let mut ext = [0u8; 8];
                f.read_exact(&mut ext)
                    .context("jxl: truncated extended box size")?;
                let full = u64::from_be_bytes(ext);
                if full < 16 {
                    bail!("jxl: invalid extended box size");
                }
                Some(full - 16)
            }
            2..=7 => bail!("jxl: invalid box size"),
            _ => Some(u64::from(size32 - 8)),
        };

        if &box_type == b"jxlc" {
            let max_read = payload_len
                .map(|l| l.min(NEEDED_CODESTREAM_BYTES as u64) as usize)
                .unwrap_or(NEEDED_CODESTREAM_BYTES);
            let mut cs = vec![0u8; max_read];
            let read_n = read_prefix(&mut f, &mut cs)?;
            if read_n < JXL_RAW_MAGIC.len() || cs[..2] != JXL_RAW_MAGIC {
                bail!("jxl: invalid codestream in jxlc box");
            }
            return parse_jxl_size_header(&cs[2..read_n]);
        }

        if &box_type == b"jxlp" {
            if let Some(len) = payload_len
                && len < 4
            {
                bail!("jxl: truncated jxlp box");
            }
            let mut idx_bytes = [0u8; 4];
            f.read_exact(&mut idx_bytes)
                .context("jxl: truncated jxlp index")?;
            let is_last = (u32::from_be_bytes(idx_bytes) & 0x8000_0000) != 0;
            let rem = payload_len.map(|l| l - 4);
            let want = NEEDED_CODESTREAM_BYTES.saturating_sub(partial.len());
            let to_read = rem.map(|l| l.min(want as u64) as usize).unwrap_or(want);
            if to_read > 0 {
                let mut chunk = vec![0u8; to_read];
                let read_n = read_prefix(&mut f, &mut chunk)?;
                partial.extend_from_slice(&chunk[..read_n]);
                if let Some(left) = rem.and_then(|l| l.checked_sub(read_n as u64))
                    && left > 0
                {
                    f.seek(SeekFrom::Current(
                        i64::try_from(left).context("jxl: box size overflow")?,
                    ))?;
                }
            } else if let Some(left) = rem
                && left > 0
            {
                f.seek(SeekFrom::Current(
                    i64::try_from(left).context("jxl: box size overflow")?,
                ))?;
            }
            if partial.len() >= NEEDED_CODESTREAM_BYTES || is_last {
                if partial.len() < JXL_RAW_MAGIC.len() || partial[..2] != JXL_RAW_MAGIC {
                    bail!("jxl: invalid codestream in jxlp box");
                }
                return parse_jxl_size_header(&partial[2..]);
            }
            if rem.is_none() {
                break;
            }
            continue;
        }

        match payload_len {
            Some(skip) => {
                f.seek(SeekFrom::Current(
                    i64::try_from(skip).context("jxl: box size overflow")?,
                ))?;
            }
            None => break,
        }
    }

    if partial.len() >= JXL_RAW_MAGIC.len() && partial[..2] == JXL_RAW_MAGIC {
        return parse_jxl_size_header(&partial[2..]);
    }
    bail!("jxl: missing codestream")
}

/// Builds a locked-down ffmpeg command for decoding a single JPEG XL frame.
/// Restricts protocols to `file,pipe`, pins the `jpegxl_pipe` demuxer (so
/// `.bin` files cannot fall back to ffmpeg's `bin` demuxer), and prefixes the
/// path with `file:` so filenames with `:` or leading `-` are never parsed as
/// protocols or flags.
fn jxl_ffmpeg_command(path: &Path, limit: u64) -> Command {
    let mut input = OsString::from("file:");
    input.push(path.as_os_str());
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg
        .args([
            "-v",
            "error",
            "-nostdin",
            "-threads",
            "2",
            "-max_pixels",
            &limit.min(i32::MAX as u64).to_string(),
            "-protocol_whitelist",
            "file,pipe",
            "-f",
            "jpegxl_pipe",
            "-i",
        ])
        .arg(&input)
        .args([
            "-map",
            "0:v:0",
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-c:v",
            "png",
            "pipe:1",
        ]);
    ffmpeg
}

fn decode_jxl(path: &Path) -> Result<Decoded> {
    decode_jxl_with_limit(path, max_pixels())
}

fn decode_jxl_with_limit(path: &Path, limit: u64) -> Result<Decoded> {
    let (w, h) = jxl_dimensions(path)?;
    if u64::from(w) * u64::from(h) > limit {
        bail!("image is {w}x{h}, over the pixel limit");
    }
    let mut ffmpeg = jxl_ffmpeg_command(path, limit);
    let out = crate::process::output(&mut ffmpeg, JXL_DECODE_LIMIT)?;
    if !out.status.success() || out.stdout.is_empty() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("ffmpeg produced no frame")
            .trim();
        bail!("jxl decode failed: {detail}");
    }
    decode_reader_with_limit(Cursor::new(&out.stdout), limit)
}

/// libheif applies the container's rotation and mirroring itself, so the
/// result is already upright.
fn decode_heif(path: &Path) -> Result<Decoded> {
    use libheif_rs::{ColorSpace, HeifContext, LibHeif, RgbChroma};
    let lib = LibHeif::new();
    let ctx = HeifContext::read_from_file(&path.to_string_lossy())?;
    let handle = ctx.primary_image_handle()?;
    if u64::from(handle.width()) * u64::from(handle.height()) > max_pixels() {
        bail!("image is over the pixel limit");
    }
    let icc = handle.color_profile_raw().map(|p| p.data);
    let image = lib.decode(&handle, ColorSpace::Rgb(RgbChroma::Rgb), None)?;
    let (w, h) = (image.width(), image.height());
    let planes = image.planes();
    let plane = planes
        .interleaved
        .context("heif: no interleaved RGB plane")?;
    let cap =
        usize::try_from(u64::from(w) * u64::from(h) * 3).context("heif: image buffer too large")?;
    let mut buf = Vec::with_capacity(cap);
    for row in 0..h as usize {
        let start = row * plane.stride;
        buf.extend_from_slice(&plane.data[start..start + w as usize * 3]);
    }
    let rgb = RgbImage::from_raw(w, h, buf).context("heif: plane size mismatch")?;
    Ok(Decoded { rgb, icc })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("atlas-decode-{tag}-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Encodes a minimal raw JPEG XL codestream header (`FF 0A` + SizeHeader)
    /// with explicit non-div8 dimensions (`ratio = 0`, 30-bit selector).
    fn raw_jxl_header(width: u32, height: u32) -> Vec<u8> {
        let mut bits: u128 = 0;
        let mut pos = 0usize;
        let mut push = |val: u32, n: usize| {
            bits |= u128::from(val) << pos;
            pos += n;
        };
        push(0, 1); // div8 = false
        push(3, 2); // height selector = 30-bit
        push(height - 1, 30);
        push(0, 3); // ratio = explicit width
        push(3, 2); // width selector = 30-bit
        push(width - 1, 30);
        let byte_len = pos.div_ceil(8);
        let mut out = Vec::with_capacity(2 + byte_len);
        out.extend_from_slice(&JXL_RAW_MAGIC);
        out.extend_from_slice(&bits.to_le_bytes()[..byte_len]);
        out
    }

    /// Wraps a raw JXL codestream in an ISO/IEC 18181-2 JXL container (`jxlc`).
    fn wrap_jxl_container_jxlc(codestream: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&JXL_CONTAINER_MAGIC);
        // ftyp box (20 bytes)
        out.extend_from_slice(&20u32.to_be_bytes());
        out.extend_from_slice(b"ftyp");
        out.extend_from_slice(b"jxl ");
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(b"jxl ");
        // jxlc box
        let box_len = (8 + codestream.len()) as u32;
        out.extend_from_slice(&box_len.to_be_bytes());
        out.extend_from_slice(b"jxlc");
        out.extend_from_slice(codestream);
        out
    }

    /// Wraps a raw JXL codestream across two `jxlp` partial codestream boxes.
    fn wrap_jxl_container_jxlp(codestream: &[u8], split_at: usize) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&JXL_CONTAINER_MAGIC);
        out.extend_from_slice(&20u32.to_be_bytes());
        out.extend_from_slice(b"ftyp");
        out.extend_from_slice(b"jxl ");
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(b"jxl ");

        let (first, second) = codestream.split_at(split_at);
        out.extend_from_slice(&((12 + first.len()) as u32).to_be_bytes());
        out.extend_from_slice(b"jxlp");
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(first);

        out.extend_from_slice(&((12 + second.len()) as u32).to_be_bytes());
        out.extend_from_slice(b"jxlp");
        out.extend_from_slice(&(0x8000_0001u32).to_be_bytes());
        out.extend_from_slice(second);
        out
    }

    fn ffmpeg_has_libjxl() -> bool {
        Command::new("ffmpeg")
            .args(["-v", "error", "-encoders"])
            .output()
            .ok()
            .is_some_and(|o| {
                o.status.success() && String::from_utf8_lossy(&o.stdout).contains("libjxl")
            })
    }

    fn make_real_raw_jxl(dir: &TempDir, name: &str, filter: &str) -> PathBuf {
        let path = dir.path(name);
        let out = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                filter,
                "-frames:v",
                "1",
                "-c:v",
                "libjxl",
            ])
            .arg(&path)
            .output()
            .expect("ffmpeg should run");
        assert!(
            out.status.success(),
            "ffmpeg libjxl encode failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        path
    }

    #[test]
    fn jxl_signature_detection_handles_raw_container_and_bin() {
        let dir = TempDir::new("sig");
        let raw_bin = dir.path("raw.bin");
        let box_bin = dir.path("box.bin");
        let not_jxl = dir.path("other.bin");
        let tiny = dir.path("tiny.bin");

        std::fs::write(&raw_bin, raw_jxl_header(16, 12)).unwrap();
        std::fs::write(&box_bin, wrap_jxl_container_jxlc(&raw_jxl_header(16, 12))).unwrap();
        std::fs::write(&not_jxl, b"\x89PNG\r\n\x1a\n12345678").unwrap();
        std::fs::write(&tiny, [0xFF]).unwrap();

        assert!(is_jxl(&raw_bin));
        assert!(is_jxl(&box_bin));
        assert!(!is_jxl(&not_jxl));
        assert!(!is_jxl(&tiny));
    }

    #[test]
    fn jxl_dimensions_parse_raw_jxlc_jxlp_and_extended_box() {
        let dir = TempDir::new("dims");

        let raw_hdr = raw_jxl_header(1920, 1080);
        let raw_path = dir.path("raw.bin");
        std::fs::write(&raw_path, &raw_hdr).unwrap();
        assert_eq!(jxl_dimensions(&raw_path).unwrap(), (1920, 1080));

        let jxlc_path = dir.path("jxlc.bin");
        std::fs::write(&jxlc_path, wrap_jxl_container_jxlc(&raw_hdr)).unwrap();
        assert_eq!(jxl_dimensions(&jxlc_path).unwrap(), (1920, 1080));

        let jxlp_path = dir.path("jxlp.bin");
        std::fs::write(&jxlp_path, wrap_jxl_container_jxlp(&raw_hdr, 5)).unwrap();
        assert_eq!(jxl_dimensions(&jxlp_path).unwrap(), (1920, 1080));

        // Extended 64-bit box size (`size == 1`) before `jxlc`.
        let mut ext_box = Vec::new();
        ext_box.extend_from_slice(&JXL_CONTAINER_MAGIC);
        ext_box.extend_from_slice(&1u32.to_be_bytes());
        ext_box.extend_from_slice(b"free");
        ext_box.extend_from_slice(&20u64.to_be_bytes()); // 16-byte header + 4-byte payload
        ext_box.extend_from_slice(&[0u8; 4]);
        ext_box.extend_from_slice(&((8 + raw_hdr.len()) as u32).to_be_bytes());
        ext_box.extend_from_slice(b"jxlc");
        ext_box.extend_from_slice(&raw_hdr);
        let ext_path = dir.path("ext.bin");
        std::fs::write(&ext_path, &ext_box).unwrap();
        assert_eq!(jxl_dimensions(&ext_path).unwrap(), (1920, 1080));

        // Truncated header fails cleanly.
        let trunc_path = dir.path("trunc.jxl");
        std::fs::write(&trunc_path, [0xFF, 0x0A, 0x00]).unwrap();
        assert!(jxl_dimensions(&trunc_path).is_err());

        // Container without codestream fails cleanly.
        let missing_cs = dir.path("missing.bin");
        std::fs::write(&missing_cs, JXL_CONTAINER_MAGIC).unwrap();
        assert!(jxl_dimensions(&missing_cs).is_err());
    }

    #[test]
    fn jxl_ffmpeg_command_enforces_protocol_and_demuxer() {
        let cmd = jxl_ffmpeg_command(Path::new("http:-weird.bin"), 12345);
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.windows(2)
                .any(|w| w == ["-protocol_whitelist", "file,pipe"])
        );
        assert!(args.windows(2).any(|w| w == ["-f", "jpegxl_pipe"]));
        assert!(args.windows(2).any(|w| w == ["-i", "file:http:-weird.bin"]));
        assert!(args.windows(2).any(|w| w == ["-max_pixels", "12345"]));
        assert!(args.contains(&"-nostdin".to_string()));
        assert!(args.windows(2).any(|w| w == ["-frames:v", "1"]));
    }

    #[test]
    fn jxl_pixel_limit_rejects_oversized_before_decode() {
        let dir = TempDir::new("limit");
        // 30_000 x 30_000 = 900 MP > default 500 MP limit. Only a header is
        // written, so this proves the check fires before ffmpeg is invoked.
        let huge_raw = raw_jxl_header(30_000, 30_000);
        let raw_bin = dir.path("huge_raw.bin");
        let box_bin = dir.path("huge_box.bin");
        std::fs::write(&raw_bin, &huge_raw).unwrap();
        std::fs::write(&box_bin, wrap_jxl_container_jxlc(&huge_raw)).unwrap();

        let err_raw = decode(&raw_bin).err().expect("raw over limit must fail");
        assert!(
            err_raw.to_string().contains("over the pixel limit"),
            "unexpected error: {err_raw}"
        );

        let err_box = decode(&box_bin).err().expect("box over limit must fail");
        assert!(
            err_box.to_string().contains("over the pixel limit"),
            "unexpected error: {err_box}"
        );
    }

    #[test]
    fn jxl_decode_raw_and_container_including_bin() {
        if !ffmpeg_has_libjxl() {
            eprintln!("ffmpeg with libjxl not available, skipping JXL decode test");
            return;
        }
        let dir = TempDir::new("e2e");
        let raw_jxl = make_real_raw_jxl(&dir, "sample.jxl", "color=c=red:s=16x12");
        let cs = std::fs::read(&raw_jxl).unwrap();
        assert_eq!(&cs[..2], &JXL_RAW_MAGIC);

        let raw_bin = dir.path("sample_raw.bin");
        let box_jxl = dir.path("sample_box.jxl");
        let box_bin = dir.path("sample_box.bin");
        let jxlp_bin = dir.path("sample_jxlp.bin");
        std::fs::write(&raw_bin, &cs).unwrap();
        std::fs::write(&box_jxl, wrap_jxl_container_jxlc(&cs)).unwrap();
        std::fs::write(&box_bin, wrap_jxl_container_jxlc(&cs)).unwrap();
        std::fs::write(&jxlp_bin, wrap_jxl_container_jxlp(&cs, 6)).unwrap();

        for path in [&raw_jxl, &raw_bin, &box_jxl, &box_bin, &jxlp_bin] {
            let decoded = decode(path).unwrap_or_else(|e| panic!("failed {}: {e}", path.display()));
            assert_eq!(decoded.rgb.dimensions(), (16, 12));
            let px = decoded.rgb.get_pixel(0, 0);
            assert!(
                px[0] > 200 && px[1] < 50 && px[2] < 50,
                "expected red, got {px:?}"
            );
        }

        // Custom pixel limit rejects a valid 16x12 (192 px) image before decode.
        let err = decode_jxl_with_limit(&raw_bin, 100)
            .err()
            .expect("custom pixel limit must reject 16x12");
        assert!(
            err.to_string().contains("over the pixel limit"),
            "unexpected error: {err}"
        );

        // Alpha channel in JXL is flattened onto white.
        let alpha_jxl = make_real_raw_jxl(&dir, "alpha.jxl", "color=c=blue@0.5:s=8x8,format=rgba");
        let alpha_bin = dir.path("alpha.bin");
        std::fs::write(&alpha_bin, std::fs::read(&alpha_jxl).unwrap()).unwrap();
        let decoded_alpha = decode(&alpha_bin).unwrap();
        assert_eq!(decoded_alpha.rgb.dimensions(), (8, 8));
        let px = decoded_alpha.rgb.get_pixel(0, 0);
        assert!(
            px[0] > 100 && px[1] > 100 && px[2] > 200,
            "expected blue@0.5 flattened on white, got {px:?}"
        );
    }
}
