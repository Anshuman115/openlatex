import argparse
import hashlib
import json
import os
import plistlib
import re
import shutil
import stat
import subprocess
import sys
from pathlib import Path, PurePosixPath


class BuildError(Exception):
    pass


REQUIRED_TOOLS = (
    "pdflatex", "xelatex", "lualatex", "bibtex", "makeindex", "perl", "biber", "xdvipdfmx",
)
REQUIRED_COMPONENTS = {"texlive", "perl", "biber", "fonts", "packages"}
MAX_RUNTIME_BYTES = 8 * 1024 * 1024 * 1024
TARGETS = {"arm64": "aarch64-apple-darwin", "x86_64": "x86_64-apple-darwin"}


def digest(path):
    value = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            value.update(block)
    return value.hexdigest()


def relative_path(value):
    if not isinstance(value, str) or not value or len(value.encode("utf-8")) > 1024:
        raise BuildError("Runtime paths must be bounded relative UTF-8 paths.")
    path = PurePosixPath(value)
    if path.is_absolute() or "\\" in value or ":" in value or any(ord(c) < 32 or ord(c) == 127 for c in value):
        raise BuildError("Runtime inventory contains an unsafe path.")
    if any(not part or part.startswith((".", "-")) or len(part.encode("utf-8")) > 255 for part in value.split("/")):
        raise BuildError("Runtime inventory contains a hidden, ambiguous, or traversing path.")
    return path


def validate_runtime(prefix, arch, explicitly_approved):
    if not explicitly_approved:
        raise BuildError("--runtime-approved is required after the lead's complete runtime source/license/relocation audit; source builds alone are not approval.")
    if prefix.is_symlink() or not prefix.is_dir():
        raise BuildError("The approved runtime prefix must be a regular directory.")
    manifest_path = prefix / "compile-runtime.json"
    if manifest_path.is_symlink() or not manifest_path.is_file() or manifest_path.stat().st_size > 16 * 1024 * 1024:
        raise BuildError("A bounded, approved compile-runtime.json inventory is required.")
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    if not isinstance(manifest, dict) or set(manifest) != {"schemaVersion", "runtimeId", "architecture", "approved", "files", "components"}:
        raise BuildError("The runtime manifest has unknown or missing fields.")
    if type(manifest["schemaVersion"]) is not int or manifest["schemaVersion"] != 1 or manifest["architecture"] != arch or manifest["approved"] is not True:
        raise BuildError("The runtime is not approved for the exact requested architecture.")
    if not isinstance(manifest["runtimeId"], str) or not re.fullmatch(r"[A-Za-z0-9_.-]{1,128}", manifest["runtimeId"]):
        raise BuildError("Runtime identity is invalid.")
    components = manifest["components"]
    if not isinstance(components, list) or not components:
        raise BuildError("Runtime component provenance is missing.")
    names = set()
    for component in components:
        if not isinstance(component, dict) or set(component) != {"name", "version", "license", "sourceSha256"}:
            raise BuildError("Runtime component provenance has unknown or missing fields.")
        if any(not isinstance(component[key], str) or not component[key].strip() for key in component):
            raise BuildError("Runtime component provenance cannot be empty.")
        if not re.fullmatch(r"[0-9a-f]{64}", component["sourceSha256"]) or component["name"] in names:
            raise BuildError("Runtime component digest is invalid or its name is repeated.")
        names.add(component["name"])
    if not REQUIRED_COMPONENTS <= names:
        raise BuildError("The approved inventory must identify TeX Live, Perl, Biber, fonts, and packages.")
    entries = manifest["files"]
    if not isinstance(entries, list) or not 1 <= len(entries) <= 200000:
        raise BuildError("Runtime inventory file count is invalid.")
    expected = {}
    folded = set()
    total = 0
    for entry in entries:
        if not isinstance(entry, dict) or set(entry) != {"path", "size", "sha256"}:
            raise BuildError("Runtime inventory entries require path, size, and SHA-256 only.")
        name = str(relative_path(entry["path"]))
        if name == "compile-runtime.json" or name.casefold() in folded:
            raise BuildError("Runtime inventory repeats a path or includes its own manifest.")
        if type(entry["size"]) is not int or entry["size"] < 0 or not isinstance(entry["sha256"], str) or not re.fullmatch(r"[0-9a-f]{64}", entry["sha256"]):
            raise BuildError("Runtime inventory size or digest is invalid.")
        total += entry["size"]
        if total > MAX_RUNTIME_BYTES:
            raise BuildError("Approved runtime exceeds its build-recipe byte budget.")
        folded.add(name.casefold())
        expected[name] = entry
    actual = set()
    for root, directories, files in os.walk(prefix, followlinks=False):
        for name in directories + files:
            path = Path(root) / name
            mode = path.lstat().st_mode
            if not (stat.S_ISDIR(mode) or stat.S_ISREG(mode)) or path.is_symlink():
                raise BuildError("Runtime links and special filesystem entries must be resolved by the audited runtime producer.")
        for name in files:
            path = Path(root) / name
            relative = path.relative_to(prefix).as_posix()
            if relative == "compile-runtime.json":
                continue
            actual.add(relative)
            entry = expected.get(relative)
            if entry is None or path.stat().st_nlink != 1 or path.stat().st_size != entry["size"] or digest(path) != entry["sha256"]:
                raise BuildError("Runtime inventory verification failed: " + relative)
    if actual != set(expected):
        raise BuildError("Runtime inventory does not exactly match the payload.")
    for tool in REQUIRED_TOOLS:
        path = prefix / "bin" / tool
        if "bin/" + tool not in expected or (tool != "biber" and not os.access(path, os.X_OK)):
            raise BuildError("The owned complete runtime lacks the executable tool: " + tool)
    for directory in ("texmf/web2c", "texmf-dist", "perl5", "fonts"):
        if not (prefix / directory).is_dir():
            raise BuildError("Runtime lacks its fixed configuration/data directory: " + directory)
    if "fonts/fonts.conf" not in expected:
        raise BuildError("A runtime-only audited Fontconfig configuration is required.")
    return manifest, digest(manifest_path)


def run(command, cwd, environment, log, records):
    records.append(command)
    with log.open("ab") as output:
        output.write(("$ " + json.dumps(command) + "\n").encode())
        output.flush()
        subprocess.run(command, cwd=cwd, env=environment, stdout=output, stderr=subprocess.STDOUT, check=True)


def capture(command, environment):
    result = subprocess.run(command, env=environment, check=True, stdout=subprocess.PIPE, text=True)
    if len(result.stdout) > 65536:
        raise BuildError("Toolchain metadata exceeded its byte budget.")
    return result.stdout.strip()


def build(arguments):
    if sys.platform != "darwin":
        raise BuildError("The native XPC service can only be built with the macOS toolchain.")
    if not re.fullmatch(r"[A-Z0-9]{10}", arguments.team_id):
        raise BuildError("--team-id must be an exact ten-character Apple signing TeamID.")
    if not arguments.signing_identity.strip() or arguments.signing_identity.strip() == "-":
        raise BuildError("An Apple Development or distribution signing identity is required; ad hoc signing is not an authenticated boundary.")
    prefix = arguments.runtime_prefix.expanduser().absolute()
    manifest, manifest_hash = validate_runtime(prefix, arguments.arch, arguments.runtime_approved)
    output = arguments.output.expanduser().absolute()
    if output.exists() or output.is_symlink():
        raise BuildError("--output must name a fresh destination.")
    repository = Path(__file__).resolve().parents[1]
    output.mkdir(parents=True)
    materials = output / "materials"
    source = materials / "source"
    source.mkdir(parents=True)
    shutil.copytree(repository / "crates/compile-worker", source / "crates/compile-worker", ignore=shutil.ignore_patterns("target", "Cargo.lock"))
    shutil.copytree(repository / "native/compile-service", source / "native/compile-service")
    (source / "scripts").mkdir()
    shutil.copyfile(Path(__file__), source / "scripts/build_compile_worker.py")
    environment = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "HOME": str(Path.home()), "LANG": "en_US.UTF-8", "MACOSX_DEPLOYMENT_TARGET": "13.0"}
    for key in ("RUSTUP_HOME", "CARGO_HOME", "DEVELOPER_DIR", "SDKROOT"):
        if key in os.environ:
            environment[key] = os.environ[key]
    cargo = shutil.which("cargo")
    rustc = shutil.which("rustc")
    if cargo is None or rustc is None:
        raise BuildError("The audited Rust toolchain is required for this build.")
    environment["RUSTC"] = rustc
    swift = capture(["/usr/bin/xcrun", "--find", "swiftc"], environment)
    sdk = capture(["/usr/bin/xcrun", "--sdk", "macosx", "--show-sdk-path"], environment)
    records = []
    log = materials / "build.log"
    crate = source / "crates/compile-worker"
    run([cargo, "generate-lockfile", "--offline", "--manifest-path", str(crate / "Cargo.toml")], source, environment, log, records)
    run([cargo, "build", "--offline", "--locked", "--release", "--target", TARGETS[arguments.arch], "--manifest-path", str(crate / "Cargo.toml")], source, environment, log, records)
    bundle = output / "Contents/XPCServices/in.openlatex.compile.xpc"
    contents = bundle / "Contents"
    executable = contents / "MacOS/in.openlatex.compile"
    executable.parent.mkdir(parents=True)
    resources = contents / "Resources"
    resources.mkdir()
    runtime = resources / "Runtime"
    shutil.copytree(prefix, runtime, copy_function=shutil.copyfile)
    for entry in manifest["files"]:
        original = prefix / entry["path"]
        (runtime / entry["path"]).chmod(0o555 if original.stat().st_mode & 0o111 else 0o444)
    validate_runtime(runtime, arguments.arch, True)
    native = source / "native/compile-service"
    library = crate / ("target/" + TARGETS[arguments.arch] + "/release/libopenlatex_compile_worker.a")
    run([swift, "-swift-version", "5", "-parse-as-library", "-O", "-sdk", sdk, "-target", arguments.arch + "-apple-macosx13.0",
         "-import-objc-header", str(crate / "include/openlatex_compile_worker.h"),
         str(native / "CompileProtocol.swift"), str(native / "Service.swift"), str(library),
         "-framework", "Foundation", "-framework", "Security", "-framework", "CryptoKit", "-lproc", "-lc++", "-o", str(executable)], source, environment, log, records)
    host = materials / "host"
    host.mkdir()
    run([swift, "-swift-version", "5", "-parse-as-library", "-O", "-sdk", sdk, "-target", arguments.arch + "-apple-macosx13.0",
         "-emit-library", "-static", "-emit-module", "-module-name", "OpenLaTeXCompileHost", "-emit-module-path", str(host / "OpenLaTeXCompileHost.swiftmodule"),
         str(native / "CompileProtocol.swift"), str(native / "HostBridge.swift"),
         "-framework", "Foundation", "-framework", "Security", "-framework", "CryptoKit", "-o", str(host / "libOpenLaTeXCompileHost.a")], source, environment, log, records)
    info = {
        "CFBundleIdentifier": "in.openlatex.compile", "CFBundleName": "OpenLaTeX Compile Service",
        "CFBundleExecutable": "in.openlatex.compile", "CFBundlePackageType": "XPC!",
        "CFBundleVersion": "1", "CFBundleShortVersionString": "0.1.0", "LSMinimumSystemVersion": "13.0",
        "OpenLaTeXTeamIdentifier": arguments.team_id, "OpenLaTeXRuntimeManifestSHA256": manifest_hash,
        "XPCService": {"ServiceType": "Application", "RunLoopType": "dispatch_main"},
    }
    (contents / "Info.plist").write_bytes(plistlib.dumps(info, sort_keys=True))
    entitlements = native / "CompileService.entitlements"
    if plistlib.loads(entitlements.read_bytes()) != {"com.apple.security.app-sandbox": True}:
        raise BuildError("Only the App Sandbox entitlement is permitted on the compile service.")
    for root, directories, files in os.walk(runtime):
        for name in files:
            path = Path(root) / name
            with path.open("rb") as handle:
                magic = handle.read(4)
            if magic in (b"\xcf\xfa\xed\xfe", b"\xfe\xed\xfa\xcf", b"\xca\xfe\xba\xbe", b"\xbe\xba\xfe\xca"):
                run(["/usr/bin/lipo", "-verify_arch", arguments.arch, str(path)], source, environment, log, records)
                path.chmod(0o755 if path.stat().st_mode & 0o111 else 0o644)
                run(["/usr/bin/codesign", "--force", "--options", "runtime", "--timestamp=none", "--sign", arguments.signing_identity, str(path)], source, environment, log, records)
    inventory = json.loads((runtime / "compile-runtime.json").read_text(encoding="utf-8"))
    for entry in inventory["files"]:
        path = runtime / entry["path"]
        entry["size"] = path.stat().st_size
        entry["sha256"] = digest(path)
    (materials / "approved-input-runtime.json").write_bytes((prefix / "compile-runtime.json").read_bytes())
    (runtime / "compile-runtime.json").write_text(json.dumps(inventory, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    info["OpenLaTeXRuntimeManifestSHA256"] = digest(runtime / "compile-runtime.json")
    (contents / "Info.plist").write_bytes(plistlib.dumps(info, sort_keys=True))
    run(["/usr/bin/codesign", "--force", "--options", "runtime", "--timestamp=none", "--entitlements", str(entitlements), "--sign", arguments.signing_identity, str(bundle)], source, environment, log, records)
    run(["/usr/bin/codesign", "--verify", "--strict", "--deep", str(bundle)], source, environment, log, records)
    run(["/usr/bin/codesign", "--verify", "--strict", "-R", 'anchor apple generic and identifier "in.openlatex.compile" and certificate leaf[subject.OU] = "' + arguments.team_id + '"', str(bundle)], source, environment, log, records)
    record = {
        "schemaVersion": 1, "architecture": arguments.arch, "teamId": arguments.team_id,
        "signingIdentity": arguments.signing_identity, "runtimeId": manifest["runtimeId"],
        "inputRuntimeManifestSha256": manifest_hash, "signedRuntimeManifestSha256": info["OpenLaTeXRuntimeManifestSHA256"],
        "cargoVersion": capture([cargo, "--version"], environment), "rustcVersion": capture([rustc, "--version", "--verbose"], environment), "swiftVersion": capture([swift, "--version"], environment),
        "sdk": sdk, "deploymentTarget": "13.0", "commands": records,
        "containmentQualified": False, "notarized": False,
        "integration": "Copy Contents/XPCServices into the final app, include CompileProtocol.swift and HostBridge.swift in the separately signed host bridge, set the identical TeamID, then sign the parent app. This recipe does not approve app integration or shipping.",
        "resourceConstraints": "Per-process rlimits and sampled descendant/disk supervision are not hard aggregate memory/process/disk limits, a per-job filesystem sandbox, or a proof of escaped-descendant cleanup. Signed hostile-fixture qualification on both architectures remains required.",
    }
    (materials / "build-record.json").write_text(json.dumps(record, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    source_inventory = {path.relative_to(source).as_posix(): digest(path) for path in source.rglob("*") if path.is_file() and "target" not in path.parts}
    (materials / "source-sha256.json").write_text(json.dumps(source_inventory, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(str(bundle))


def main():
    parser = argparse.ArgumentParser(description="Build a separately sandboxed, mutually authenticated bundled macOS compile XPC service from a previously approved complete runtime.")
    parser.add_argument("--arch", required=True, choices=TARGETS)
    parser.add_argument("--team-id", required=True)
    parser.add_argument("--signing-identity", required=True)
    parser.add_argument("--runtime-prefix", required=True, type=Path)
    parser.add_argument("--runtime-approved", action="store_true")
    parser.add_argument("--output", "--outputfresh", dest="output", required=True, type=Path)
    arguments = parser.parse_args()
    try:
        build(arguments)
    except (BuildError, OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, "Compile service build failed: " + str(error) + "\n")


if __name__ == "__main__":
    main()
