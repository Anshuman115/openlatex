import argparse
import collections
import fnmatch
import hashlib
import json
import os
import re
import shutil
import struct
import subprocess
import sys
import tarfile
from pathlib import Path

from runtime_sources import SourceError, extract_source, verify_source


VERSION = "2026"
RELEASE_DATE = "2026-03-02"
SOURCE_SHA256 = "32ea827edd3fb80a682ffbdf95d7ba6139ff074516e660c8923260fc82f5e0f0"
SYSTEM_PATH = "/usr/bin:/bin:/usr/sbin:/sbin"
REQUIRED_TOOLS = (
    "pdftex",
    "xetex",
    "luatex",
    "luahbtex",
    "xdvipdfmx",
    "bibtex",
    "makeindex",
    "synctex",
    "texlua",
)
LICENSED_COMPONENTS = (
    "texk/web2c",
    "texk/kpathsea",
    "texk/dvipdfm-x",
    "texk/makeindexk",
    "libs/freetype2",
    "libs/graphite2",
    "libs/harfbuzz",
    "libs/icu",
    "libs/libpaper",
    "libs/libpng",
    "libs/lua53",
    "libs/pplib",
    "libs/teckit",
    "libs/xpdf",
    "libs/zlib",
    "libs/zziplib",
)
LICENSE_PREFIXES = ("copying", "copyright", "licence", "license", "notice", "legal")
RECONFIGURE_SUBDIRS = (
    "texk/web2c",
    "texk/dvipdfm-x",
    "texk/makeindexk",
) + tuple(path for path in LICENSED_COMPONENTS if path.startswith("libs/"))
CONFIGURE_OPTIONS = (
    "--disable-all-pkgs",
    "--disable-native-texlive-build",
    "--disable-multiplatform",
    "--disable-shared",
    "--enable-static",
    "--enable-largefile",
    "--disable-missing",
    "--without-x",
    "--disable-ipc",
    "--enable-web2c",
    "--enable-web-progs",
    "--enable-synctex",
    "--enable-pdftex",
    "--enable-pdftex-synctex",
    "--enable-xetex",
    "--enable-xetex-synctex",
    "--enable-luatex",
    "--enable-luahbtex",
    "--disable-tex",
    "--disable-etex",
    "--disable-uptex",
    "--disable-euptex",
    "--disable-aleph",
    "--disable-hitex",
    "--disable-luajittex",
    "--disable-luajithbtex",
    "--disable-mp",
    "--disable-pmp",
    "--disable-texprof",
    "--disable-upmp",
    "--disable-mf",
    "--disable-mflua",
    "--disable-mfluajit",
    "--enable-dvipdfm-x",
    "--enable-makeindexk",
)
CPU_TYPES = {"arm64": 0x0100000C, "x86_64": 0x01000007}
MACHO_64 = 0xFEEDFACF
FAT_MAGIC = 0xCAFEBABE
FAT_CIGAM = 0xBEBAFECA
LOG_TAIL = 200


def positive_integer(value):
    try:
        result = int(value)
    except ValueError:
        raise argparse.ArgumentTypeError("Jobs must be a positive integer.")
    if result < 1:
        raise argparse.ArgumentTypeError("Jobs must be a positive integer.")
    return result


def deployment_target(value):
    if re.fullmatch(r"[1-9][0-9]*(?:\.[0-9]+){0,2}", value) is None:
        raise argparse.ArgumentTypeError("Deployment target must be a macOS version number.")
    return value


def fresh_path(value):
    value = value.expanduser()
    if value.exists() or value.is_symlink():
        raise SourceError("Build destination already exists: " + str(value))
    return value.resolve()


def run_capture(command, directory, environment):
    print("Running " + json.dumps(command), flush=True)
    result = subprocess.run(
        command,
        cwd=str(directory),
        env=environment,
        check=True,
        stdout=subprocess.PIPE,
        stderr=None,
        text=True,
    )
    value = result.stdout.strip()
    if not value or len(value) > 65536:
        raise SourceError("Unexpected toolchain metadata from " + command[-1])
    print(value, flush=True)
    return value


def run_logged(command, directory, environment, log, description):
    print("Running " + json.dumps(command), flush=True)
    log.parent.mkdir(parents=True, exist_ok=True)
    tail = collections.deque(maxlen=LOG_TAIL)
    with log.open("w", encoding="utf-8", errors="replace") as output:
        output.write("$ " + json.dumps(command) + "\n")
        output.flush()
        process = subprocess.Popen(
            command,
            cwd=str(directory),
            env=environment,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            encoding="utf-8",
            errors="replace",
            bufsize=1,
        )
        for line in process.stdout:
            output.write(line)
            output.flush()
            tail.append(line)
        status = process.wait()
    if status != 0:
        raise SourceError(
            description + " failed with exit status " + str(status)
            + "; full log: " + str(log) + "\n" + "".join(tail)
        )


def normalized_command(command, locations):
    normalized = []
    for argument in command:
        for path, name in locations:
            argument = argument.replace(str(path), name)
        normalized.append(argument)
    return normalized


def source_root(extraction):
    entries = sorted(extraction.iterdir())
    if len(entries) != 1 or not entries[0].is_dir():
        raise SourceError("Pinned archive must contain exactly one source directory.")
    root = entries[0]
    if not (root / "configure").is_file() or not (root / "texk").is_dir():
        raise SourceError("Pinned archive does not contain a TeX Live source root.")
    version_text = (root / "version.ac").read_text(encoding="utf-8")
    tardate_text = (root / "tardate.ac").read_text(encoding="utf-8")
    version = re.search(r"m4_define\(\[tex_live_version\], \[([^]]+)\]\)", version_text)
    tardate = re.search(r"m4_define\(\[tex_live_tardate\], \[([^]]+)\]\)", tardate_text)
    if version is None or tardate is None:
        raise SourceError("Pinned source does not declare a TeX Live version and release date.")
    if version.group(1) != VERSION or tardate.group(1) != RELEASE_DATE:
        raise SourceError(
            "Pinned source is TeX Live " + version.group(1) + " (" + tardate.group(1)
            + "), not " + VERSION + " (" + RELEASE_DATE + ")."
        )
    return root


def reusable_source(work, arguments, prefix):
    extraction = work / "extracted"
    if not extraction.is_dir():
        raise SourceError("--reuse-build found no extracted source in the work directory: " + str(extraction))
    source = source_root(extraction)
    config_status = work / "build" / "config.status"
    if not config_status.is_file():
        raise SourceError("--reuse-build requires a configured build tree: " + str(config_status))
    text = config_status.read_text(encoding="utf-8", errors="replace")
    configured = re.search(r"^ac_cs_config='(.*)'\s*$", text, re.MULTILINE)
    if configured is None:
        raise SourceError("Configured build tree has no recorded configure command: " + str(config_status))
    tokens = configured.group(1).split()
    if "--prefix=" + str(prefix) not in tokens:
        raise SourceError("Configured build tree was created for a different install prefix.")
    missing = [option for option in CONFIGURE_OPTIONS if option not in tokens]
    if missing:
        raise SourceError("Configured build tree used different configure options: " + ", ".join(missing))
    previous_flags = re.search(r'^S\["CXXFLAGS"\]="([^"]*)"', text, re.MULTILINE)
    if previous_flags is None or "-arch " + arguments.arch not in previous_flags.group(1):
        raise SourceError("Configured build tree was not created for the " + arguments.arch + " architecture.")
    metadata_path = work / "build-configuration.json"
    if metadata_path.is_file():
        try:
            metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
        except ValueError:
            raise SourceError("Work directory build configuration is not valid JSON: " + str(metadata_path))
        expected = {
            "archive_sha256": arguments.sha256,
            "arch": arguments.arch,
            "deployment_target": arguments.deployment_target,
            "prefix": str(prefix),
            "configure_options": list(CONFIGURE_OPTIONS),
        }
        for name, value in expected.items():
            if metadata.get(name) != value:
                raise SourceError(
                    "Work directory build configuration does not match the requested "
                    + name.replace("_", " ") + ": " + str(metadata.get(name))
                )
    return source


def is_license_name(name):
    name = name.lower()
    if name.startswith(LICENSE_PREFIXES):
        return True
    return name == "ftl.txt" or fnmatch.fnmatch(name, "gplv*.txt")


def license_files(source):
    files = []
    missing = []
    for component in LICENSED_COMPONENTS:
        directory = source / component
        if not directory.is_dir():
            raise SourceError("Pinned source is missing the component: " + component)
        found = []
        for root, directories, names in os.walk(directory):
            directories.sort()
            for name in sorted(names):
                path = Path(root) / name
                if is_license_name(name) and path.is_file():
                    found.append(path)
        if found:
            files.append((component, found))
        else:
            missing.append(component)
    return files, missing


def copy_licenses(source, prefix, components):
    copied = []
    for _component, paths in components:
        for path in sorted(paths):
            relative = path.relative_to(source)
            destination = prefix / "licenses" / relative
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(path, destination)
            copied.append(str(destination.relative_to(prefix)))
    return sorted(copied)


def macho_cpu_type(path):
    with path.open("rb") as stream:
        header = stream.read(8)
    if len(header) != 8:
        raise SourceError("Installed tool is not a Mach-O binary: " + str(path))
    magic, cpu_type = struct.unpack("<II", header)
    if magic in (FAT_MAGIC, FAT_CIGAM):
        raise SourceError("Installed tool is a universal binary, not a thin build: " + str(path))
    if magic != MACHO_64:
        raise SourceError("Installed tool is not a 64-bit Mach-O binary: " + str(path))
    return cpu_type


def file_identity(path):
    digest = hashlib.sha256()
    size = 0
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
            size += len(block)
    return {"sha256": digest.hexdigest(), "bytes": size}


def installed_tools(prefix, arch):
    binary_directory = prefix / "bin"
    if not binary_directory.is_dir():
        raise SourceError("Installed prefix has no bin directory: " + str(binary_directory))
    identities = {}
    for name in REQUIRED_TOOLS:
        entry = binary_directory / name
        if not (entry.is_file() or entry.is_symlink()):
            raise SourceError("Build did not produce the required tool: bin/" + name)
        if not os.access(str(entry), os.X_OK):
            raise SourceError("Required tool is not executable: bin/" + name)
        target = entry.resolve()
        if prefix not in target.parents:
            raise SourceError("Required tool resolves outside the private prefix: bin/" + name)
        if not target.is_file():
            raise SourceError("Required tool does not resolve to a regular file: bin/" + name)
        if macho_cpu_type(target) != CPU_TYPES[arch]:
            raise SourceError("Required tool is not a native " + arch + " Mach-O binary: bin/" + name)
        identity = file_identity(target)
        identity["path"] = str(entry.relative_to(prefix))
        if entry.is_symlink():
            identity["link_target"] = os.readlink(str(entry))
        identities[name] = identity
    additional = sorted(path.name for path in binary_directory.iterdir() if path.name not in REQUIRED_TOOLS)
    return identities, additional


def build(arguments):
    if sys.platform != "darwin":
        raise SourceError("This recipe requires macOS and Apple's command-line developer tools.")
    if arguments.sha256 != SOURCE_SHA256:
        raise SourceError(
            "This recipe is pinned to the official TeX Live " + VERSION + " source SHA-256: " + SOURCE_SHA256
        )
    archive = arguments.archive.expanduser().resolve(strict=True)
    prefix = fresh_path(arguments.prefix)
    if arguments.reuse_build:
        existing_work = arguments.work_dir.expanduser()
        if not existing_work.is_dir():
            raise SourceError("--reuse-build requires an existing work directory: " + str(existing_work))
        work = existing_work.resolve()
    else:
        work = fresh_path(arguments.work_dir)
    if work == prefix or work in prefix.parents or prefix in work.parents:
        raise SourceError(
            "Work directory and install prefix must be separate, non-overlapping directories, "
            "and the install prefix must be new."
        )
    verify_source(archive, arguments.sha256)

    work.mkdir(parents=True, exist_ok=arguments.reuse_build)
    home = work / "home"
    temporary = work / "tmp"
    logs = work / "logs"
    build_directory = work / "build"
    home.mkdir(exist_ok=True)
    temporary.mkdir(exist_ok=True)
    logs.mkdir(exist_ok=True)
    if arguments.reuse_build:
        for name in ("configure", "build", "install"):
            previous = logs / (name + ".log")
            if previous.is_file():
                previous.replace(logs / (name + ".previous.log"))
    environment = {
        "PATH": SYSTEM_PATH,
        "HOME": str(home),
        "TMPDIR": str(temporary),
        "LC_ALL": "C",
        "LANG": "C",
        "MACOSX_DEPLOYMENT_TARGET": arguments.deployment_target,
    }
    architecture = ["/usr/bin/arch", "-" + arguments.arch]
    sdk_command = architecture + ["/usr/bin/xcrun", "--sdk", "macosx", "--show-sdk-path"]
    sdk = Path(run_capture(sdk_command, work, environment)).resolve(strict=True)
    if not sdk.is_dir():
        raise SourceError("xcrun did not identify a macOS SDK directory.")
    environment["SDKROOT"] = str(sdk)
    compiler_command = architecture + ["/usr/bin/xcrun", "--sdk", "macosx", "--find", "clang"]
    compiler = Path(run_capture(compiler_command, work, environment)).resolve(strict=True)
    compiler_cxx = compiler.with_name("clang++")
    if not compiler_cxx.is_file():
        raise SourceError("The selected toolchain has no clang++ driver: " + str(compiler_cxx))
    identity_command = architecture + ["/usr/bin/clang", "--version"]
    compiler_identity = run_capture(identity_command, work, environment)

    for path in (work, prefix, sdk):
        if re.fullmatch(r"[A-Za-z0-9_./+@:-]+", str(path)) is None:
            raise SourceError(
                "TeX Live configure requires build, prefix, and SDK paths without whitespace or shell metacharacters: "
                + str(path)
            )

    if arguments.reuse_build:
        source = reusable_source(work, arguments, prefix)
    else:
        extraction = extract_source(archive, work / "extracted")
        source = source_root(extraction)

    regenerated_makefiles = []
    if arguments.reuse_build:
        # TeX Live configures a subdirectory only when its Makefile is absent, and
        # make drives that recursion, so a resumed build must drop them to pick up
        # the current compiler flags.
        for subdir in RECONFIGURE_SUBDIRS:
            makefile = build_directory / subdir / "Makefile"
            if makefile.is_file():
                makefile.unlink()
                regenerated_makefiles.append(str(makefile.relative_to(work)))

    flags = (
        "-O2 -g -arch " + arguments.arch
        + " -isysroot " + str(sdk)
        + " -mmacosx-version-min=" + arguments.deployment_target
    )
    cxx_flags = flags + " -std=c++17"
    environment["CFLAGS"] = flags
    environment["CXXFLAGS"] = cxx_flags
    environment["OBJCXXFLAGS"] = cxx_flags
    environment["LDFLAGS"] = flags
    environment["CPPFLAGS"] = "-isysroot " + str(sdk) + " -mmacosx-version-min=" + arguments.deployment_target
    environment["CC"] = str(compiler)
    environment["CXX"] = str(compiler_cxx)
    environment["OBJC"] = str(compiler)
    environment["OBJCXX"] = str(compiler_cxx)

    build_directory.mkdir(exist_ok=arguments.reuse_build)
    configure = architecture + [
        "/bin/sh",
        str(source / "configure"),
        "--prefix=" + str(prefix),
    ] + list(CONFIGURE_OPTIONS)
    make = architecture + [
        "/usr/bin/make",
        "-j" + str(arguments.jobs),
        "OBJCXXFLAGS=" + cxx_flags,
        "all",
    ]
    install = architecture + ["/usr/bin/make", "install"]
    configuration = {
        "archive": str(archive),
        "archive_sha256": arguments.sha256,
        "arch": arguments.arch,
        "deployment_target": arguments.deployment_target,
        "prefix": str(prefix),
        "configure_options": list(CONFIGURE_OPTIONS),
        "configure_command": configure,
        "compiler_flags": flags,
        "cxx_flags": cxx_flags,
        "regenerated_makefiles": regenerated_makefiles,
        "source_root": source.name,
    }
    (work / "build-configuration.json").write_text(
        json.dumps(configuration, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    run_logged(configure, build_directory, environment, logs / "configure.log", "TeX Live configure")
    run_logged(make, build_directory, environment, logs / "build.log", "TeX Live build")

    prefix.mkdir(parents=True, exist_ok=False)
    run_logged(install, build_directory, environment, logs / "install.log", "TeX Live install")
    tools, additional_tools = installed_tools(prefix, arguments.arch)

    components, missing_licenses = license_files(source)
    provenance = prefix / "source"
    archive_directory = provenance / "archive"
    archive_directory.mkdir(parents=True)
    retained_archive = archive_directory / archive.name
    shutil.copyfile(archive, retained_archive)
    verify_source(retained_archive, arguments.sha256)
    recipe = Path(__file__).resolve()
    shutil.copyfile(recipe, provenance / recipe.name)
    shutil.copyfile(recipe.with_name("runtime_sources.py"), provenance / "runtime_sources.py")
    licenses = copy_licenses(source, prefix, components)

    locations = (
        (source, "${SOURCE}"),
        (prefix, "${PREFIX}"),
        (work, "${WORK}"),
        (sdk, "${SDKROOT}"),
    )
    commands = {"configure": configure, "build": make, "install": install}
    record = {
        "component": "texlive",
        "version": VERSION,
        "release_date": RELEASE_DATE,
        "archive_sha256": arguments.sha256,
        "arch": arguments.arch,
        "deployment_target": arguments.deployment_target,
        "compiler": {
            "driver": "/usr/bin/clang",
            "selected_path": str(compiler),
            "identity": compiler_identity,
        },
        "sdk_root": str(sdk),
        "compiler_flags": flags,
        "cxx_flags": cxx_flags,
        "environment": environment,
        "configure_options": list(CONFIGURE_OPTIONS),
        "commands": commands,
        "normalized_commands": {
            name: normalized_command(command, locations) for name, command in commands.items()
        },
        "toolchain_commands": {
            "sdk": sdk_command,
            "compiler": compiler_command,
            "identity": identity_command,
        },
        "tools": {
            "arch": "/usr/bin/arch",
            "shell": "/bin/sh",
            "xcrun": "/usr/bin/xcrun",
            "clang": "/usr/bin/clang",
            "make": "/usr/bin/make",
        },
        "work_directory": str(work),
        "build_directory": str(build_directory),
        "reused_build": arguments.reuse_build,
        "regenerated_makefiles": regenerated_makefiles,
        "build_logs": {
            "configure": str(logs / "configure.log"),
            "build": str(logs / "build.log"),
            "install": str(logs / "install.log"),
        },
        "source_archive": str(retained_archive.relative_to(prefix)),
        "source_root": source.name,
        "configure_source": source.name + "/configure",
        "selected_tool_names": list(REQUIRED_TOOLS),
        "tools_installed": tools,
        "additional_tool_names": additional_tools,
        "licenses": licenses,
        "license_files_not_found": missing_licenses,
        "build_recipe": "source/" + recipe.name,
        "build_recipe_dependencies": ["source/runtime_sources.py"],
    }
    (prefix / "build-record.json").write_text(
        json.dumps(record, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    print(
        "Built private TeX Live " + VERSION + " for " + arguments.arch + " at " + str(prefix),
        flush=True,
    )


def main():
    parser = argparse.ArgumentParser(
        description="Build a pinned, private, native TeX Live engine and helper subset from source on macOS."
    )
    parser.add_argument("--archive", required=True, type=Path)
    parser.add_argument("--sha256", required=True)
    parser.add_argument("--work-dir", required=True, type=Path)
    parser.add_argument("--prefix", required=True, type=Path)
    parser.add_argument("--arch", required=True, choices=("arm64", "x86_64"))
    parser.add_argument("--jobs", type=positive_integer, default=4)
    parser.add_argument("--deployment-target", type=deployment_target, default="14.0")
    parser.add_argument(
        "--reuse-build",
        action="store_true",
        help="rebuild an existing work directory in place after validating its extraction and configuration",
    )
    arguments = parser.parse_args()
    try:
        build(arguments)
    except subprocess.CalledProcessError as error:
        parser.exit(
            1,
            "TeX Live build failed with exit status " + str(error.returncode) + ": "
            + json.dumps(error.cmd)[:4096] + "\n",
        )
    except (SourceError, OSError, ValueError, tarfile.TarError) as error:
        parser.exit(1, "TeX Live build failed: " + str(error) + "\n")


if __name__ == "__main__":
    main()
