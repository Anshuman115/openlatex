#!/usr/bin/env python3
"""Rebuild THIRD_PARTY_NOTICES.txt from the licence files of the crates the app links."""

import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TARGETS = ("aarch64-apple-darwin", "x86_64-apple-darwin")
NOTICE = re.compile(r"licen[cs]e|notice|copying|copyright|unlicense|^(OFL|UFL)\.txt$", re.I)
# Font notices that are named after the font.
FONT_NOTICES = re.compile(r"^(Hack-Regular|egui-icons)\.txt$")
# Repositories whose crates are published without a licence file, and its text copied from there.
UPSTREAM = {
    "github.com/AccessKit/accesskit": (
        "accesskit.txt", "accesskit-apache.txt", "accesskit-chromium.txt",
    ),
    "github.com/SSheldon/rust-dispatch": ("dispatch.txt",),
    "github.com/aclysma/profiling": ("profiling.txt",),
    "github.com/emilk/egui": ("egui.txt",),
    "github.com/madsmtm/objc2": ("objc2.txt",),
}  # fmt: skip

INTRODUCTION = """# Third-party notices

OpenLaTeX original application code is licensed under the MIT License. Dependencies keep their upstream licenses; the application license does not replace them.

## Scope

This inventory covers the crates linked into the macOS app for Apple silicon and Intel, build-time crates, and the data inside them: the interface fonts, the standard PDF fonts, the predefined PDF character maps and the color profiles. `scripts/build_notices.py` writes it from the locked dependencies. TeX, Perl and Biber are not part of the app and need their own review before they are added.

The Visual editor reads the Georgia font that macOS installs. The app does not contain it.

## Source and redistribution

Keep the notices below when distributing the app. The source archive of each package is linked, and `Cargo.lock` records its checksum.

The objc2 family contains bindings derived from Apple SDK headers. Its notice is kept below; the Apple SDK terms also apply to a distribution.
"""


def run(*command):
    return subprocess.run(
        command, cwd=ROOT, check=True, capture_output=True, text=True
    ).stdout


def linked():
    """Name and version of every crate the app uses on either Mac architecture."""
    found = set()
    for target in TARGETS:
        tree = run(
            "cargo", "tree", "--locked", "-p", "openlatex-desktop", "-e", "normal,build",
            "--target", target, "--prefix", "none", "-f", "{p}",
        )  # fmt: skip
        for line in tree.splitlines():
            name, version = line.split()[:2]
            found.add((name, version.removeprefix("v")))
    return found


def notice_files(folder):
    files = []
    for path in sorted(folder.rglob("*")):
        named = NOTICE.search(path.name) or FONT_NOTICES.search(path.name)
        if not path.is_file() or path.stat().st_size == 0 or not named:
            continue
        if path.suffix in {".rs", ".toml", ".py", ".sh", ".hbs", ".json", ".yml"}:
            continue
        if {"tests", "benches", "examples", "target"} & set(path.relative_to(folder).parts):
            continue
        files.append(path)
    return files


def main():
    metadata = json.loads(run("cargo", "metadata", "--locked", "--format-version", "1"))
    packages = {(p["name"], p["version"]): p for p in metadata["packages"] if p["source"]}
    folders = {p["name"]: Path(p["manifest_path"]).parent for p in packages.values()}
    upstream = {
        repository: [ROOT / "scripts/notices" / file for file in files]
        for repository, files in UPSTREAM.items()
    }
    texts, rows, missing = {}, [], []
    for key in sorted(linked() & packages.keys()):
        package = packages[key]
        name, version = key
        files = notice_files(Path(package["manifest_path"]).parent)
        if name == "alloc-stdlib" and not files:
            files = notice_files(folders["alloc-no-stdlib"])
        for repository, copied in upstream.items():
            # The egui font crate has notices for its fonts, but not for its code.
            if repository in package["repository"] and (not files or "egui" in repository):
                files += copied
        if not files:
            missing.append(f"{name} {version} ({package['license']}) {package['repository']}")
            continue
        links = []
        for path in files:
            text = path.read_text(encoding="utf-8", errors="replace").strip("\n")
            text = "\n".join(line.rstrip() for line in text.splitlines())
            number = texts.setdefault(text, len(texts) + 1)
            link = f"[N{number:03}](#n{number:03})"
            if link not in links:
                links.append(link)
        archive = f"https://crates.io/api/v1/crates/{name}/{version}/download"
        rows.append(
            f"| `{name}` | {version} | {package['license']} | [Archive]({archive}) "
            f"| {', '.join(links)} |"
        )
    if missing:
        sys.exit("No licence file found for:\n" + "\n".join(missing))
    parts = [
        INTRODUCTION,
        "## Components\n",
        "| Package | Version | Declared license | Source | Notices |",
        "| --- | --- | --- | --- | --- |",
        *rows,
        "\n## Upstream notice texts",
    ]
    for text, number in texts.items():
        fence = "````" if "```" in text else "```"
        parts.append(f"\n### N{number:03}\n\n{fence}text\n{text}\n{fence}")
    (ROOT / "THIRD_PARTY_NOTICES.txt").write_text("\n".join(parts) + "\n", encoding="utf-8")
    print(f"{len(rows)} packages, {len(texts)} notice texts")


if __name__ == "__main__":
    main()
