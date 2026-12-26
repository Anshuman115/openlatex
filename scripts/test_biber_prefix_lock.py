import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from build_biber_runtime import prefix_lock
from runtime_sources import SourceError


class PrefixLockTests(unittest.TestCase):
    def test_another_process_cannot_mutate_a_prefix_while_its_build_is_active(self):
        with tempfile.TemporaryDirectory() as temporary:
            prefix = Path(temporary) / "perl"
            prefix.mkdir()
            code = "from pathlib import Path\nfrom build_biber_runtime import prefix_lock\nfrom runtime_sources import SourceError\nimport sys\ntry:\n with prefix_lock(Path(sys.argv[1])): pass\nexcept SourceError:\n sys.exit(23)\n"
            with prefix_lock(prefix):
                child = subprocess.run([sys.executable, "-c", code, str(prefix)], cwd=Path(__file__).parent, capture_output=True, timeout=30)
                self.assertEqual(child.returncode, 23, child.stderr.decode(errors="replace"))
            child = subprocess.run([sys.executable, "-c", code, str(prefix)], cwd=Path(__file__).parent, capture_output=True, timeout=30)
            self.assertEqual(child.returncode, 0, child.stderr.decode(errors="replace"))

    def test_a_lock_symlink_or_hardlink_cannot_modify_an_unrelated_file(self):
        for kind in ("symlink", "hardlink"):
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                prefix = root / "perl"
                prefix.mkdir()
                victim = root / "private.txt"
                victim.write_text("Unrelated private content")
                lock = root / ".perl.biber-build.lock"
                if kind == "symlink":
                    lock.symlink_to(victim)
                else:
                    os.link(victim, lock)
                with self.assertRaises((OSError, SourceError)):
                    with prefix_lock(prefix):
                        self.fail("A redirected build lock was accepted")
                self.assertEqual(victim.read_text(), "Unrelated private content")


if __name__ == "__main__":
    unittest.main()
