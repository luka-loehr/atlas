"""Frame provenance for interrupted runs, independent of tar order or timestamps."""
import hashlib
import json
import struct
import zlib

KEY = "AtlasFrame"
IEND = b"\x00\x00\x00\x00IEND\xaeB\x60\x82"


def signature(files, settings):
    payload = json.dumps([files, settings], sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(payload.encode()).hexdigest()


def stamp(file, source, frame):
    """Add an ancillary PNG chunk without decoding or recompressing pixels."""
    data = f"{KEY}\x00{source}:{frame}".encode("ascii")
    chunk = b"tEXt" + data
    with file.open("r+b") as output:
        output.seek(-len(IEND), 2)
        if output.read() != IEND:
            raise ValueError(f"incomplete PNG frame {frame}")
        output.seek(-len(IEND), 2)
        output.write(struct.pack(">I", len(data)) + chunk)
        output.write(struct.pack(">I", zlib.crc32(chunk)) + IEND)
