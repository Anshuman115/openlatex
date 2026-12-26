import importlib.util
import json
import os
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("compile_recipe", ROOT / "scripts/build_compile_worker.py")
RECIPE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(RECIPE)


class RuntimeInventoryTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.runtime = Path(self.directory.name) / "runtime"
        self.runtime.mkdir()
        for directory in ("bin", "texmf/web2c", "texmf-dist", "perl5", "fonts"):
            (self.runtime / directory).mkdir(parents=True, exist_ok=True)
        for tool in RECIPE.REQUIRED_TOOLS:
            path = self.runtime / "bin" / tool
            path.write_bytes(b"owned-runtime-test-payload")
            path.chmod(0o555)
        (self.runtime / "fonts/fonts.conf").write_bytes(b"test fixture configuration")
        self.manifest = {
            "schemaVersion": 1, "runtimeId": "fixture-runtime", "architecture": "arm64", "approved": True,
            "components": [{"name": name, "version": "fixture-1", "license": "AGPL-3.0-only", "sourceSha256": "a" * 64} for name in sorted(RECIPE.REQUIRED_COMPONENTS)],
            "files": [{"path": path.relative_to(self.runtime).as_posix(), "size": path.stat().st_size, "sha256": RECIPE.digest(path)} for path in sorted(self.runtime.rglob("*")) if path.is_file()],
        }
        self.save()

    def save(self):
        (self.runtime / "compile-runtime.json").write_text(json.dumps(self.manifest), encoding="utf-8")

    def test_explicit_approval_is_required_even_for_complete_manifest(self):
        with self.assertRaises(RECIPE.BuildError):
            RECIPE.validate_runtime(self.runtime, "arm64", False)
        manifest, digest = RECIPE.validate_runtime(self.runtime, "arm64", True)
        self.assertEqual(manifest["runtimeId"], "fixture-runtime")
        self.assertEqual(len(digest), 64)

    def test_changed_payload_fails_hash_verification(self):
        (self.runtime / "bin/pdflatex").chmod(0o755)
        (self.runtime / "bin/pdflatex").write_bytes(b"changed")
        with self.assertRaises(RECIPE.BuildError):
            RECIPE.validate_runtime(self.runtime, "arm64", True)

    def test_uninventoried_payload_is_not_silently_bundled(self):
        (self.runtime / "unexpected").write_bytes(b"not-audited")
        with self.assertRaises(RECIPE.BuildError):
            RECIPE.validate_runtime(self.runtime, "arm64", True)

    def test_cross_architecture_manifest_is_rejected(self):
        with self.assertRaises(RECIPE.BuildError):
            RECIPE.validate_runtime(self.runtime, "x86_64", True)

    def test_metadata_and_traversal_paths_cannot_enter_runtime_inventory(self):
        for name in ("../outside", "a//b", "/outside", ".openlatex/history", "a\\b", "a/./b"):
            with self.subTest(path=name), self.assertRaises(RECIPE.BuildError):
                RECIPE.relative_path(name)

    def test_links_are_rejected_instead_of_followed(self):
        path = self.runtime / "bin/pdflatex"
        path.unlink()
        os.symlink("/bin/echo", path)
        with self.assertRaises(RECIPE.BuildError):
            RECIPE.validate_runtime(self.runtime, "arm64", True)

    def test_missing_component_license_blocks_bundling(self):
        self.manifest["components"][0]["license"] = ""
        self.save()
        with self.assertRaises(RECIPE.BuildError):
            RECIPE.validate_runtime(self.runtime, "arm64", True)

    def test_non_object_and_boolean_schema_fail_with_controlled_errors(self):
        for value in ([], 1, None, {**self.manifest, "schemaVersion": True}):
            with self.subTest(value=value):
                (self.runtime / "compile-runtime.json").write_text(json.dumps(value), encoding="utf-8")
                with self.assertRaises(RECIPE.BuildError):
                    RECIPE.validate_runtime(self.runtime, "arm64", True)


if __name__ == "__main__":
    unittest.main()
