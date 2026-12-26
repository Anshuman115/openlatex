import io
import tarfile
import tempfile
import unittest
from pathlib import Path

from runtime_sources import SourceError, extract_source, verify_source


class RuntimeSourceTests(unittest.TestCase):
    def test_corrupt_source_bytes_cannot_pass_a_pinned_digest(self):
        with tempfile.TemporaryDirectory() as directory:
            archive = Path(directory) / "source.tar"
            archive.write_bytes(b"abX")
            with self.assertRaises(SourceError):
                verify_source(archive, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")

    def test_a_parent_path_in_the_archive_cannot_modify_an_outside_file(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            outside = root / "private.txt"
            outside.write_bytes(b"Private original")
            archive = root / "source.tar"
            with tarfile.open(archive, "w") as target:
                entry = tarfile.TarInfo("../private.txt")
                entry.size = 7
                target.addfile(entry, io.BytesIO(b"Changed"))
            with self.assertRaises(SourceError):
                extract_source(archive, root / "extracted")
            self.assertEqual(outside.read_bytes(), b"Private original")
            self.assertFalse((root / "extracted").exists())

    def test_an_escaping_archive_symlink_cannot_redirect_a_later_write(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            outside = root / "private"
            outside.mkdir()
            (outside / "keep.txt").write_bytes(b"Private original")
            archive = root / "source.tar"
            with tarfile.open(archive, "w") as target:
                link = tarfile.TarInfo("source/escape")
                link.type = tarfile.SYMTYPE
                link.linkname = "../../private"
                target.addfile(link)
                entry = tarfile.TarInfo("source/escape/keep.txt")
                entry.size = 7
                target.addfile(entry, io.BytesIO(b"Changed"))
            with self.assertRaises(SourceError):
                extract_source(archive, root / "extracted")
            self.assertEqual((outside / "keep.txt").read_bytes(), b"Private original")
            self.assertFalse((root / "extracted").exists())

    def test_a_contained_source_symlink_is_preserved_without_copying_its_target(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            archive = root / "source.tar"
            with tarfile.open(archive, "w") as target:
                entry = tarfile.TarInfo("source/lib/source.c")
                entry.size = 3
                target.addfile(entry, io.BytesIO(b"abc"))
                link = tarfile.TarInfo("source/lib/current.c")
                link.type = tarfile.SYMTYPE
                link.linkname = "source.c"
                target.addfile(link)
            extract_source(archive, root / "extracted")
            self.assertTrue((root / "extracted/source/lib/current.c").is_symlink())
            self.assertEqual((root / "extracted/source/lib/current.c").read_bytes(), b"abc")

    def test_extraction_never_overwrites_an_existing_destination(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            archive = root / "source.tar"
            with tarfile.open(archive, "w") as target:
                entry = tarfile.TarInfo("keep.txt")
                entry.size = 7
                target.addfile(entry, io.BytesIO(b"Changed"))
            destination = root / "extracted"
            destination.mkdir()
            (destination / "keep.txt").write_bytes(b"Original")
            with self.assertRaises(SourceError):
                extract_source(archive, destination)
            self.assertEqual((destination / "keep.txt").read_bytes(), b"Original")


    def test_chained_links_cannot_escape_after_lexical_normalization(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            archive = root / "source.tar"
            with tarfile.open(archive, "w") as target:
                parent = tarfile.TarInfo("source/up")
                parent.type = tarfile.SYMTYPE
                parent.linkname = ".."
                target.addfile(parent)
                escape = tarfile.TarInfo("source/escape")
                escape.type = tarfile.SYMTYPE
                escape.linkname = "up/.."
                target.addfile(escape)
            with self.assertRaises(SourceError):
                extract_source(archive, root / "extracted")
            self.assertFalse((root / "extracted").exists())

if __name__ == "__main__":
    unittest.main()
