"""Small CPU-only runtime checks. Execute with python3 -m unittest here."""
import io
import struct
import tarfile
import tempfile
import unittest
import zlib
from pathlib import Path
from unittest.mock import patch

import checkpoint
import runner


class RuntimeTests(unittest.TestCase):
    def unpack(self, entries):
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / "project.tar"
            target = Path(root) / "project"
            target.mkdir()
            with tarfile.open(path, "w:gz") as archive:
                for name, kind in entries:
                    entry = tarfile.TarInfo(name)
                    entry.type = kind
                    entry.mode = 0o4755
                    entry.size = 3 if entry.isfile() else 0
                    archive.addfile(entry, io.BytesIO(b"abc"))
            runner.extract(path, target)
            return [(p.relative_to(target), p.stat().st_mode & 0o7000)
                    for p in target.rglob("*") if p.is_file()]

    def test_extract_keeps_no_special_permissions(self):
        self.assertEqual(self.unpack([(".", tarfile.DIRTYPE), ("./nested/app", tarfile.REGTYPE)]),
                         [(Path("nested/app"), 0)])

    def test_rejects_bad_archive_members(self):
        for name, kind in [("/tmp/entry", tarfile.REGTYPE), ("../entry", tarfile.REGTYPE),
                            ("app", tarfile.SYMTYPE), ("app", tarfile.LNKTYPE),
                            ("app", tarfile.FIFOTYPE), ("app", tarfile.BLKTYPE)]:
            with self.subTest(name=name, kind=kind), self.assertRaises(ValueError):
                self.unpack([(name, kind)])

    def test_rejects_duplicate_members(self):
        with self.assertRaises(FileExistsError):
            self.unpack([("app", tarfile.REGTYPE), ("./app", tarfile.REGTYPE)])

    def test_workers_are_bounded(self):
        with patch.dict("os.environ", {"ATLAS_WORKERS": "0"}):
            with patch("runner.sp.check_output", return_value="8192"):
                self.assertEqual(runner.workers({}, 1920, 1080), 4)
                self.assertLess(runner.workers({}, 3840, 2160), 4)
            with patch("runner.sp.check_output", return_value="1400"):
                self.assertEqual(runner.workers({}, 1920, 1080), 1)
            for value in (True, -1, 9):
                with self.assertRaises(ValueError):
                    runner.workers({"workers": value}, 1920, 1080)

    def test_checkpoint_matches_input_and_settings_regardless_of_order(self):
        files = {"base.blend": "aaa", "texture.png": "bbb"}
        settings = ["base.blend", 640, 480, 24, 16, "OPTIX", "CYCLES"]
        source = checkpoint.signature(files, settings)
        self.assertEqual(source, checkpoint.signature(dict(reversed(list(files.items()))), settings))
        self.assertNotEqual(source, checkpoint.signature({**files, "texture.png": "ccc"}, settings))
        self.assertNotEqual(source, checkpoint.signature(files, [*settings[:-1], "EEVEE"]))

    def test_frame_stamp_keeps_pixels_and_checks_end_marker(self):
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / "frame.png"
            prefix = b"unchanged pixel data"
            path.write_bytes(prefix)
            with self.assertRaises(ValueError):
                checkpoint.stamp(path, "abc", 13)
            path.write_bytes(prefix + checkpoint.IEND)
            checkpoint.stamp(path, "abc", 13)
            data = b"AtlasFrame\0abc:13"
            chunk = b"tEXt" + data
            expected = (prefix + struct.pack(">I", len(data)) + chunk
                        + struct.pack(">I", zlib.crc32(chunk)) + checkpoint.IEND)
            self.assertEqual(path.read_bytes(), expected)


if __name__ == "__main__":
    unittest.main()
