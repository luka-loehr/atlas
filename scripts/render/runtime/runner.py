"""One isolated render attempt. No host paths, credentials or job queue access."""
import hashlib
import json
import os
import shutil
import stat
import subprocess as sp
import tarfile
import time
from pathlib import Path

import checkpoint

ROOT = Path("/work")
PROJECT = ROOT / "project"
OUTPUT = ROOT / "output"
INPUT = Path("/input")
TOOLS = Path(__file__).parent
CODECS = ("h264_nvenc", "hevc_nvenc", "av1_nvenc", "libx264", "png")


def require(ok, message):
    if not ok:
        raise ValueError(message)


def relative(name):
    require(isinstance(name, str) and name and "\0" not in name, "invalid path")
    path = Path(name)
    require(not path.is_absolute() and ".." not in path.parts, "path outside project")
    require(len(path.parts) <= 64 and len(name.encode()) < 4096, "path too deep")
    return path


def extract(source, root, fingerprint=False):
    """Use a fresh directory, no links, no archive-controlled ownership or permissions."""
    files = {}
    size = 0
    with tarfile.open(source, "r|*", bufsize=1024 * 1024) as archive:
        for index, info in enumerate(archive):
            require(index < 100_000, "archive has more than 100,000 entries")
            dest = root / relative(info.name)
            require(info.isdir() or info.isfile(), "only ordinary files and directories allowed")
            require(not info.issparse() and info.size >= 0, "sparse or invalid archive member")
            size += info.size
            require(size <= 32 * 1024**3, "archive exceeds 32 GiB unpacked")
            if info.isdir():
                dest.mkdir(parents=True, exist_ok=True)
            else:
                dest.parent.mkdir(parents=True, exist_ok=True)
                with archive.extractfile(info) as inp, dest.open("xb") as out:
                    digest = hashlib.sha256() if fingerprint else None
                    while block := inp.read(1024 * 1024):
                        out.write(block)
                        if digest:
                            digest.update(block)
                    if digest and dest.relative_to(root).parts[0] != "resume":
                        files[str(dest.relative_to(root))] = digest.hexdigest()
                if info.mode & 0o111:
                    dest.chmod(0o775)
    return files


def option(job, key, default, low, high):
    value = job.get(key, default)
    require(type(value) is int and low <= value <= high, f"invalid {key}, expected {low}..{high}")
    return value


def workers(job, width, height):
    count = option(job, "workers", int(os.getenv("ATLAS_WORKERS", "0")), 0, 8)
    if count:
        return count
    # Reserve GPU space for the graphics context. Limit concurrent high-resolution
    # scenes and cap the number of Blender instances on small host partitions.
    free = sp.check_output(
        ["nvidia-smi", "--query-gpu=memory.free", "--format=csv,noheader,nounits"],
        text=True,
    )
    per_worker = max(1600, 1100 + width * height * 180 // 2**20)
    available = int(free.splitlines()[0]) - 768
    return max(1, min(4, available // per_worker))


def encoder(codec):
    if codec == "libx264":
        return ["-c:v", codec, "-preset", "veryfast", "-crf", "17"]
    return ["-c:v", codec, "-preset", "p5", "-rc", "vbr", "-cq", "17", "-b:v", "0"]


def verify_movie(path, frames, width, height):
    result = sp.check_output([
        "ffprobe", "-v", "error", "-select_streams", "v:0",
        "-show_entries", "stream=nb_frames,width,height,codec_name", "-of", "json", path,
    ], text=True)
    stream = json.loads(result)["streams"][0]
    require((stream["width"], stream["height"]) == (width, height), "output dimensions differ")
    require(int(stream.get("nb_frames", -1)) == frames, "encoded frame count differs")
    print("ATLAS_VERIFIED", json.dumps(stream))


def check_png(path, width, height):
    from PIL import Image
    with Image.open(path) as image:
        require(image.format == "PNG" and image.size == (width, height), "invalid checkpoint")
        image.load()
        return image.info.get(checkpoint.KEY)


def render_scene(job, entry, output, codec, width, height, count, files):
    first = option(job, "start", 1, 0, 1_000_000)
    last = option(job, "end", first, first, 1_000_000)
    total = last - first + 1
    count = min(count, total)
    require(total <= 100_000, "too many frames")
    fps = option(job, "fps", 30, 1, 240)
    samples = option(job, "samples", 48, 1, 65_536)
    denoiser = job.get("denoiser", "OPTIX")
    require(denoiser in ("OPTIX", "OPENIMAGEDENOISE", "NONE"), "unknown denoiser")
    engine = job.get("engine", "CYCLES").upper()
    require(engine in ("CYCLES", "EEVEE"), "unknown engine")
    movie = codec != "png"
    require(not movie or not (width % 2 or height % 2), "video needs even dimensions")
    require(not movie or output.suffix.lower() in (".mp4", ".mov"), "expected .mp4 or .mov")
    keep = not movie or job.get("keep_frames", False) or "resume_from" in job
    require(type(keep) is bool, "keep_frames must be boolean")
    require(not keep or total + int(movie) <= 20_000, "too many retained frames")
    if keep:
        require(entry.relative_to(PROJECT).parts[0] != "resume", "reserved checkpoint path")
    source = checkpoint.signature(files, [
        str(entry.relative_to(PROJECT)), width, height, fps, samples, denoiser, engine,
    ])
    ext = "png" if keep else "bmp"
    # Uncompressed frames normally live only in shared memory. Backpressure
    # bounds the ring to two in-flight images per worker.
    small = 2 * count * (width * height * 4 + 65536) < shutil.disk_usage("/dev/shm").free // 2
    frames = OUTPUT if keep else (Path("/dev/shm") if small else ROOT) / "frames"
    frames.mkdir(exist_ok=True)
    resumed = 0
    if keep:
        for folder in (Path("/previous"), PROJECT / "resume"):
            if not folder.is_dir():
                continue
            for f in folder.glob("frame_*.png"):
                number = f.stem[6:]
                if not number.isdigit() or not first <= int(number) <= last:
                    continue
                require(stat.S_ISREG(f.lstat().st_mode), "non-file checkpoint")
                dest = frames / f"frame_{int(number):04d}.png"
                if not dest.exists():
                    tag = check_png(f, width, height)
                    if tag is None and folder == PROJECT / "resume":
                        print(f"Importing manually supplied frame {number} without provenance")
                    else:
                        require(tag == f"{source}:{int(number)}", f"checkpoint mismatch on {number}")
                    temporary = ROOT / ".import.png"
                    shutil.copyfile(f, temporary)
                    if tag is None:
                        checkpoint.stamp(temporary, source, int(number))
                    temporary.replace(dest)
                    resumed += 1
    config = dict(first=first, last=last, count=count, width=width, height=height,
                  fps=fps, samples=samples, denoiser=denoiser, engine=engine,
                  directory=str(frames), keep=keep, extension=ext, source=source)
    print("ATLAS_RENDER", json.dumps(config), "resumed", resumed)
    children = {}
    encode = None
    try:
        if movie:
            encode = sp.Popen([
                "ffmpeg", "-nostdin", "-v", "error", "-xerror", "-y",
                "-f", "image2pipe", "-vcodec", ext, "-framerate", str(fps), "-i", "-",
                *encoder(codec), "-pix_fmt", "yuv420p", "-movflags", "+faststart", output,
            ], stdin=sp.PIPE)
        for i in range(count):
            if all((frames / f"frame_{f:04d}.{ext}").exists() for f in range(first+i, last+1, count)):
                continue
            children[i] = sp.Popen([
                "blender", "--background", "--factory-startup", "--disable-autoexec",
                entry, "--threads", str(min(8, max(2, 8 // count))),
                "--python-exit-code", "1", "-P", TOOLS / "cycles.py", "--", str(i), json.dumps(config),
            ])
        for f in range(first, last+1):
            frame = frames / f"frame_{f:04d}.{ext}"
            while not frame.exists():
                statuses = [proc.poll() for proc in children.values()]
                if any(code not in (0, None) for code in statuses):
                    raise RuntimeError(f"Blender worker failed: {statuses}")
                owner = children.get((f - first) % count)
                if (owner is None or owner.poll() is not None) and not frame.exists():
                    raise RuntimeError(f"missing frame {f}")
                if encode and encode.poll() is not None:
                    raise RuntimeError("encoder stopped early")
                time.sleep(0.01)
            if encode:
                with frame.open("rb") as src:
                    shutil.copyfileobj(src, encode.stdin, 1024 * 1024)
                if not keep:
                    frame.unlink()
            else:
                check_png(frame, width, height)
            print(f"ATLAS_PROGRESS {f-first+1}/{total}")
        for proc in children.values():
            require(proc.wait() == 0, "Blender worker failed")
        if encode:
            encode.stdin.close()
            require(encode.wait() == 0, "encoder failed")
            verify_movie(output, total, width, height)
        elif total == 1:
            require(output.suffix.lower() == ".png", "expected .png")
            frame.replace(output)
    finally:
        for proc in list(children.values()) + ([encode] if encode else []):
            if proc.poll() is None:
                proc.kill()
                proc.wait()


def native(entry, args):
    compiler = {".c": "cc", ".cpp": "c++", ".cc": "c++", ".cu": "nvcc", ".rs": "rustc"}
    if entry.suffix in compiler:
        flags = {".rs": ["--edition=2024", "-O"], ".cu": ["-O3", "-arch=native"]}.get(
            entry.suffix, ["-O3"])
        binary = ROOT / "render-native"
        sp.run([compiler[entry.suffix], *flags, entry, "-o", binary], check=True)
        entry = binary
    elif not os.access(entry, os.X_OK):
        entry.chmod(0o775)
    sp.run([entry, *args], check=True)


def run(job, files):
    kind = job["kind"]
    require(isinstance(kind, str), "missing kind")
    width = option(job, "width", 1920, 1, 16384)
    height = option(job, "height", 1080, 1, 16384)
    count = workers(job, width, height)
    codec = job.get("codec", "h264_nvenc")
    require(codec in CODECS, "unknown codec")
    entry = PROJECT / relative(job["entry"]) if job.get("entry") else None
    require((kind == "ffmpeg" and not entry) or (entry and entry.is_file()), "missing entry")
    page = kind == "browser" and entry.suffix.lower() in (".html", ".htm")
    output = OUTPUT / relative(job.get("output") or ("render.png" if page or codec == "png" else "render.mp4"))
    output.parent.mkdir(exist_ok=True, parents=True)
    raw = job.get("args", [])
    require(isinstance(raw, list) and all(isinstance(s, str) for s in raw), "invalid args")
    args = [s.replace("{output_dir}", str(OUTPUT)).replace("{output}", str(output)) for s in raw]
    os.environ.update(ATLAS_OUTPUT_DIR=str(OUTPUT), ATLAS_OUTPUT=str(output),
                      ATLAS_WORKERS=str(count), ATLAS_JOB="/input/job.json",
                      ATLAS_WIDTH=str(width), ATLAS_HEIGHT=str(height))
    if kind == "blender":
        if entry.suffix.lower() == ".py":
            sp.run(["blender", "--background", "--factory-startup", "--disable-autoexec",
                    "--python-exit-code", "1", "-P", entry, "--", *args], check=True)
        else:
            require(entry.suffix.lower() == ".blend", "Blender expects a .blend or .py")
            render_scene(job, entry, output, codec, width, height, count, files)
    elif kind == "ffmpeg":
        command = ["ffmpeg", "-nostdin", "-v", "error", "-xerror", "-y"]
        if entry:
            if job.get("hw_decode"):
                decoder = sp.check_output([
                    "ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries",
                    "stream=codec_name", "-of", "csv=p=0", entry,
                ], text=True).strip()
                require(decoder in {"h264", "hevc", "av1", "mjpeg", "vp8", "vp9", "vc1"},
                        "no NVDEC decoder for the input")
                # Explicit CUVID selection prevents FFmpeg quietly decoding on
                # the CPU when a hardware context cannot be initialized.
                command.extend(["-hwaccel", "cuda", "-hwaccel_output_format", "cuda",
                                "-c:v", decoder + "_cuvid"])
            command.extend(["-i", entry])
        if not args:
            require(entry and codec != "png", "provide ffmpeg args or a video entry")
            args = [*encoder(codec), "-c:a", "aac", output]
        sp.run([*command, *args], check=True)
    elif kind == "native":
        native(entry, args)
    elif kind == "remotion":
        require(args, "Remotion requires a composition ID")
        require(codec in ("h264_nvenc", "hevc_nvenc", "libx264"),
                "Remotion supports H.264 and HEVC output")
        acceleration = "disable" if codec == "libx264" else "required"
        video = "h265" if codec == "hevc_nvenc" else "h264"
        sp.run(["remotion", "render", entry, args[0], output,
                f"--browser-executable={os.environ['CHROME']}", f"--concurrency={count}",
                "--gl=vulkan", f"--hardware-acceleration={acceleration}", f"--codec={video}",
                *args[1:]], check=True)
    elif page:
        require(output.suffix.lower() == ".png", "browser screenshots need a .png filename")
        sp.run(["node", TOOLS / "browser.cjs", entry, output, *args], check=True)
    else:
        launcher = {"shell": "bash", "python": "python3", "node": "node", "browser": "node"}
        require(kind in launcher, "unknown kind")
        sp.run([launcher[kind], entry, *args], check=True)
    require(stat.S_ISDIR(OUTPUT.lstat().st_mode), "invalid output directory")
    artifacts = 0
    for p in OUTPUT.rglob("*"):
        mode = p.lstat().st_mode
        require(stat.S_ISREG(mode) or stat.S_ISDIR(mode), "invalid output type")
        if stat.S_ISREG(mode) and p.stat().st_size:
            artifacts += 1
    require(artifacts, "job produced no output files")
    print("ATLAS_COMPLETE", artifacts)


def main():
    os.umask(0o002)
    PROJECT.mkdir()
    OUTPUT.mkdir()
    (ROOT / "home").mkdir(exist_ok=True)
    (ROOT / "node_modules").symlink_to(TOOLS / "node_modules")
    Path(os.environ["XDG_RUNTIME_DIR"]).mkdir(mode=0o700, exist_ok=True)
    job = json.loads((INPUT / "job.json").read_bytes())
    files = extract(INPUT / "project.tar", PROJECT, job["kind"] == "blender")
    os.chdir(PROJECT)
    run(job, files)


if __name__ == "__main__":
    main()
