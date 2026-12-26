import tempfile
import unittest
from pathlib import Path

from verify_fixtures import FixtureError, prepare_fixture, select_workflow


class FixtureBoundaryTests(unittest.TestCase):
    def test_refuses_a_fixture_root_outside_the_fixture_directory(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            fixtures = root / "fixtures"
            fixtures.mkdir()
            (root / "private.tex").write_text("Private document")
            with self.assertRaises(FixtureError):
                prepare_fixture(fixtures, {"root": "..", "entry": "private.tex"}, root / "stage")

    def test_refuses_symbolic_links_without_copying_their_targets(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            fixture = root / "fixtures" / "paper"
            fixture.mkdir(parents=True)
            (fixture / "main.tex").write_text("Original source")
            secret = root / "secret.tex"
            secret.write_text("Private source")
            (fixture / "linked.tex").symlink_to(secret)
            with self.assertRaises(FixtureError):
                prepare_fixture(root / "fixtures", {"root": "paper", "entry": "main.tex"}, root / "stage")
            self.assertFalse((root / "stage" / "linked.tex").exists())

    def test_stages_a_copy_without_modifying_original_source(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            fixture = root / "fixtures" / "paper"
            fixture.mkdir(parents=True)
            source = b"\\documentclass{article}\r\n% Keep this comment\r\n"
            (fixture / "main.tex").write_bytes(source)
            stage = root / "stage"
            prepare_fixture(root / "fixtures", {"root": "paper", "entry": "main.tex"}, stage)
            (stage / "main.tex").write_text("Changed staged copy")
            self.assertEqual((fixture / "main.tex").read_bytes(), source)

    def test_does_not_execute_failure_fixtures_without_a_container(self):
        fixture = {
            "compilePolicy": "container-only",
            "engines": ["pdflatex"],
            "workflow": [{"tool": "{engine}", "args": ["main.tex"]}],
        }
        with self.assertRaises(FixtureError):
            select_workflow(fixture, "pdflatex")

    def test_rejects_arbitrary_workflow_executables(self):
        fixture = {
            "compilePolicy": "authored-local",
            "engines": ["pdflatex"],
            "workflow": [{"tool": "/bin/sh", "args": ["-c", "echo unsafe"]}],
        }
        with self.assertRaises(FixtureError):
            select_workflow(fixture, "pdflatex")

    def test_rejects_shell_escape_even_for_an_authored_fixture(self):
        fixture = {
            "compilePolicy": "authored-local",
            "engines": ["pdflatex"],
            "workflow": [{"tool": "{engine}", "args": ["--shell-escape", "main.tex"]}],
        }
        with self.assertRaises(FixtureError):
            select_workflow(fixture, "pdflatex")


if __name__ == "__main__":
    unittest.main()
