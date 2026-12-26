import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import unicodedata
from pathlib import Path


class FixtureError(Exception):
    pass


ENGINES = {"pdflatex", "xelatex", "lualatex"}
TOOLS = ENGINES | {"bibtex", "biber", "makeindex", "makeglossaries"}


def prepare_fixture(fixtures_root, fixture, stage):
    fixtures_root = fixtures_root.resolve(strict=True)
    source = (fixtures_root / fixture["root"]).resolve(strict=True)
    if source == fixtures_root or fixtures_root not in source.parents:
        raise FixtureError("Fixture root must remain inside the fixture directory.")
    entry = source / fixture["entry"]
    if not entry.is_file() or source not in entry.resolve().parents:
        raise FixtureError("Fixture entry must be a file inside its project.")
    if stage.resolve() == source or source in stage.resolve().parents:
        raise FixtureError("Fixture output must not overwrite its source project.")
    for path in source.rglob("*"):
        if path.is_symlink():
            raise FixtureError("Fixture staging does not follow symbolic links: " + str(path))
    shutil.copytree(source, stage)
    return stage / fixture["entry"]


def select_workflow(fixture, engine):
    if fixture.get("compilePolicy") != "authored-local":
        raise FixtureError("This fixture requires the contained compiler and cannot run locally.")
    if engine not in ENGINES or engine not in fixture["engines"]:
        raise FixtureError("Unsupported engine for this fixture: " + engine)
    result = []
    for step in fixture["workflow"]:
        tool = engine if step["tool"] == "{engine}" else step["tool"]
        arguments = step["args"]
        if tool not in TOOLS or not isinstance(arguments, list):
            raise FixtureError("Unapproved fixture workflow executable or argument format.")
        if any(not isinstance(argument, str) for argument in arguments):
            raise FixtureError("Workflow arguments must be strings.")
        for argument in arguments:
            if argument.lstrip("-").split("=", 1)[0] in {"shell-escape", "enable-write18", "output-directory", "jobname"}:
                raise FixtureError("Fixture workflow cannot enable shell escape or redirect output.")
            if not argument.startswith("-") and (Path(argument).is_absolute() or ".." in Path(argument).parts):
                raise FixtureError("Fixture workflow argument escapes the staged project.")
        command = [tool]
        if tool in ENGINES and "-no-shell-escape" not in arguments:
            command.append("-no-shell-escape")
        command.extend(arguments)
        result.append(command)
    return result


def run_command(command, cwd, environment=None):
    try:
        process = subprocess.run(command, cwd=cwd, env=environment, capture_output=True, text=True, errors="replace", timeout=120)
    except (OSError, subprocess.TimeoutExpired) as error:
        raise FixtureError("Cannot run fixture command: " + str(error)) from error
    if process.returncode:
        raise FixtureError("Command failed: " + " ".join(command) + "\n" + process.stdout[-5000:] + process.stderr[-2000:])
    return process.stdout


def normalized(text):
    return " ".join(unicodedata.normalize("NFC", text).split())


def verify_output(fixture, stage, pdf):
    metadata = run_command(["pdfinfo", str(pdf)], stage)
    page_match = re.search(r"^Pages:\s+(\d+)\s*$", metadata, re.MULTILINE)
    if not page_match:
        raise FixtureError("PDF page count is unavailable.")
    page_count = int(page_match.group(1))
    expected_count = fixture["expected"].get("pdfPageCount")
    if expected_count is not None and page_count != expected_count:
        raise FixtureError("PDF page count: expected {}, got {}.".format(expected_count, page_count))
    text = run_command(["pdftotext", "-layout", str(pdf), "-"], stage)
    for assertion in fixture["expected"].get("pdfText", []):
        selected = text
        if assertion.get("page") is not None:
            page = str(assertion["page"])
            selected = run_command(["pdftotext", "-f", page, "-l", page, "-layout", str(pdf), "-"], stage)
        literal = normalized(assertion["literal"])
        actual_count = normalized(selected).count(literal)
        if actual_count == 0 or ("count" in assertion and actual_count != assertion["count"]):
            raise FixtureError("PDF text assertion failed: {!r}, occurrences {}.".format(assertion["literal"], actual_count))
    return {"pages": page_count, "pdfSha256": hashlib.sha256(pdf.read_bytes()).hexdigest()}


def verify_fixture(fixtures_root, fixture, engine, tex_bin, output_root):
    workflow = select_workflow(fixture, engine)
    stage = output_root / fixture["id"] / engine
    stage.parent.mkdir(parents=True, exist_ok=True)
    prepare_fixture(fixtures_root, fixture, stage)
    environment = dict(os.environ)
    environment["PATH"] = str(tex_bin) + os.pathsep + environment.get("PATH", "")
    for relative_command in workflow:
        command = [str(tex_bin / relative_command[0])] + relative_command[1:]
        run_command(command, stage, environment)
    final_log = stage / (Path(fixture["entry"]).stem + ".log")
    if final_log.is_file():
        log_text = final_log.read_text(errors="replace")
        if re.search(r"(?:Citation|Reference) .+ undefined|There were undefined references|Please .*Biber|Rerun to get cross-references|Missing character:", log_text):
            raise FixtureError("The final build still has unresolved references, citations, or missing glyphs.")
    pdf = stage / (Path(fixture["entry"]).stem + ".pdf")
    if not pdf.is_file():
        raise FixtureError("The workflow did not produce the expected PDF: " + str(pdf))
    evidence = verify_output(fixture, stage, pdf)
    evidence.update({"id": fixture["id"], "engine": engine, "pdf": str(pdf)})
    return evidence


def main():
    parser = argparse.ArgumentParser(description="Compile original local fixtures and verify real PDF text and page counts.")
    parser.add_argument("--manifest", type=Path, default=Path(__file__).resolve().parents[1] / "tests/fixture-manifest.json")
    parser.add_argument("--tex-bin", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--fixture", action="append", default=[])
    parser.add_argument("--engine", choices=sorted(ENGINES), action="append", default=[])
    arguments = parser.parse_args()
    manifest = json.loads(arguments.manifest.read_text())
    fixtures_root = arguments.manifest.resolve().parent / "fixtures"
    requested = set(arguments.fixture)
    known = {fixture["id"] for fixture in manifest["fixtures"]}
    if requested - known:
        parser.error("Unknown fixture ids: " + ", ".join(sorted(requested - known)))
    evidence = []
    skipped = []
    failures = []
    for fixture in manifest["fixtures"]:
        if requested and fixture["id"] not in requested:
            continue
        if fixture["expected"]["build"] != "success":
            skipped.append({"id": fixture["id"], "reason": "Requires contained compilation or is a source-only fixture."})
            continue
        engines = [engine for engine in fixture["engines"] if not arguments.engine or engine in arguments.engine]
        for engine in engines:
            try:
                result = verify_fixture(fixtures_root, fixture, engine, arguments.tex_bin.resolve(), arguments.output.resolve())
                evidence.append(result)
                print("PASS {} [{}]: {} pages".format(fixture["id"], engine, result["pages"]))
            except FixtureError as error:
                failures.append({"id": fixture["id"], "engine": engine, "error": str(error)})
                print("FAIL {} [{}]: {}".format(fixture["id"], engine, error), file=sys.stderr)
    if not evidence and not failures:
        failures.append({"error": "No successful compilation scenario was selected."})
    report = {"passed": evidence, "failed": failures, "skipped": skipped}
    arguments.output.mkdir(parents=True, exist_ok=True)
    (arguments.output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print("Results: {} passed, {} failed, {} intentionally not compiled.".format(len(evidence), len(failures), len(skipped)))
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
