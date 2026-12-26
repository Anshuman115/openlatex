import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
from pathlib import Path

from runtime_sources import SourceError, extract_source, verify_source


VERSION = "5.44.0"
SOURCE_SHA256 = "505cf43912e9480495c344c70260452e32aa2a73c546a026b3f100053b23ce91"
SYSTEM_PATH = "/usr/bin:/bin:/usr/sbin:/sbin"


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


def run(command, directory, environment, capture=False):
    print("Running " + json.dumps(command), flush=True)
    result = subprocess.run(
        command,
        cwd=str(directory),
        env=environment,
        check=True,
        stdout=subprocess.PIPE if capture else None,
        stderr=None,
        text=True,
    )
    if capture:
        value = result.stdout.strip()
        if not value or len(value) > 65536:
            raise SourceError("Unexpected toolchain metadata from " + command[-1])
        print(value, flush=True)
        return value
    return None


def normalized_command(command, locations):
    normalized = []
    for argument in command:
        for path, name in locations:
            argument = argument.replace(str(path), name)
        normalized.append(argument)
    return normalized


def build(arguments):
    if sys.platform != "darwin":
        raise SourceError("This recipe requires macOS and Apple's command-line developer tools.")
    if arguments.sha256 != SOURCE_SHA256:
        raise SourceError("This recipe is pinned to the official Perl " + VERSION + " source SHA-256: " + SOURCE_SHA256)
    archive = arguments.archive.expanduser().resolve(strict=True)
    work = fresh_path(arguments.work_dir)
    prefix = fresh_path(arguments.prefix)
    if work == prefix or work in prefix.parents or prefix in work.parents:
        raise SourceError("Work directory and install prefix must be separate, non-overlapping fresh directories.")
    verify_source(archive, arguments.sha256)

    work.mkdir(parents=True, exist_ok=False)
    home = work / "home"
    temporary = work / "tmp"
    home.mkdir()
    temporary.mkdir()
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
    sdk = Path(run(sdk_command, work, environment, capture=True)).resolve(strict=True)
    if not sdk.is_dir():
        raise SourceError("xcrun did not identify a macOS SDK directory.")
    environment["SDKROOT"] = str(sdk)
    compiler_command = architecture + ["/usr/bin/xcrun", "--sdk", "macosx", "--find", "clang"]
    compiler = Path(run(compiler_command, work, environment, capture=True)).resolve(strict=True)
    identity_command = architecture + ["/usr/bin/clang", "--version"]
    compiler_identity = run(identity_command, work, environment, capture=True)

    # Configure embeds values in shell fragments and cannot safely quote arbitrary paths.
    for path in (work, prefix, sdk):
        if re.fullmatch(r"[A-Za-z0-9_./+@:-]+", str(path)) is None:
            raise SourceError("Perl Configure requires build, prefix, and SDK paths without whitespace or shell metacharacters: " + str(path))

    prefix.mkdir(parents=True, exist_ok=False)
    provenance = prefix / "source"
    provenance.mkdir()
    archive_directory = provenance / "archive"
    archive_directory.mkdir()
    retained_archive = archive_directory / archive.name
    shutil.copyfile(archive, retained_archive)
    verify_source(retained_archive, arguments.sha256)
    extraction = extract_source(retained_archive, work / "extracted")
    source = extraction / ("perl-" + VERSION)
    if list(extraction.iterdir()) != [source] or not source.is_dir():
        raise SourceError("Pinned archive does not contain the expected Perl " + VERSION + " source root.")
    version_header = (source / "patchlevel.h").read_text(encoding="utf-8")
    version_parts = []
    for name in ("PERL_REVISION", "PERL_VERSION", "PERL_SUBVERSION"):
        match = re.search(r"^#define\s+" + name + r"\s+([0-9]+)\b", version_header, re.MULTILINE)
        if match is None:
            raise SourceError("Source patchlevel.h is missing " + name)
        version_parts.append(match.group(1))
    if ".".join(version_parts) != VERSION:
        raise SourceError("Source patchlevel.h does not match the pinned Perl version.")
    for filename in ("Artistic", "Copying", "README"):
        shutil.copyfile(source / filename, provenance / filename)
    recipe = Path(__file__).resolve()
    shutil.copyfile(recipe, provenance / recipe.name)
    shutil.copyfile(recipe.with_name("runtime_sources.py"), provenance / "runtime_sources.py")

    flags = "-arch " + arguments.arch + " -isysroot " + str(sdk) + " -mmacosx-version-min=" + arguments.deployment_target
    configure = architecture + [
        "/bin/sh", str(source / "Configure"), "-de",
        "-Dprefix=" + str(prefix),
        "-Dinstallstyle=lib/perl5",
        "-Duserelocatableinc",
        "-Uuseshrplib",
        "-Dusethreads",
        "-Duse64bitall",
        "-Dusedl",
        "-Uinstallusrbinperl",
        "-Udarwin_distribution",
        "-Uusevendorprefix",
        "-Uusesitecustomize",
        "-Dvendorprefix=",
        "-Dotherlibdirs=",
        "-Dinc_version_list=none",
        "-Dcc=/usr/bin/clang",
        "-Dld=/usr/bin/clang",
        "-Dar=/usr/bin/ar",
        "-Dranlib=/usr/bin/ranlib",
        "-Dmake=/usr/bin/make",
        "-Dccflags=" + flags,
        "-Dcppflags=" + flags,
        "-Dldflags=" + flags,
        "-Alddlflags=" + flags,
        "-Dlocincpth=",
        "-Dloclibpth=",
        "-Aclear:locincpth",
        "-Aclear:loclibpth",
        "-Dlibpth=" + str(sdk / "usr/lib"),
        "-Dglibpth=" + str(sdk / "usr/lib"),
        "-Dlibswanted=m c pthread",
        "-Dlibs=-lm -lc -lpthread",
        "-Ui_db",
        "-Ui_gdbm",
        "-Ui_ndbm",
        "-Ui_gdbm_ndbm",
        "-Ui_gdbmndbm",
        "-Ui_dbm",
        "-Ui_rpcsvcdbm",
        "-Ud_ndbm",
        "-Dnoextensions=DB_File GDBM_File NDBM_File ODBM_File",
    ]
    make = architecture + ["/usr/bin/make", "-j" + str(arguments.jobs)]
    install = architecture + ["/usr/bin/make", "install"]
    for command in (configure, make, install):
        run(command, source, environment)

    interpreter = prefix / "bin/perl"
    if not interpreter.is_file() or not os.access(interpreter, os.X_OK):
        raise SourceError("Perl installation did not produce an executable prefix/bin/perl.")
    if prefix not in interpreter.resolve().parents:
        raise SourceError("Installed Perl interpreter resolves outside the private prefix.")
    for filename in ("config.sh", "config.h"):
        shutil.copyfile(source / filename, provenance / filename)
    locations = ((source, "${SOURCE}"), (prefix, "${PREFIX}"), (work, "${WORK}"), (sdk, "${SDKROOT}"))
    commands = {"configure": configure, "build": make, "install": install}
    record = {
        "component": "perl",
        "version": VERSION,
        "archive_sha256": arguments.sha256,
        "arch": arguments.arch,
        "deployment_target": arguments.deployment_target,
        "compiler": {"driver": "/usr/bin/clang", "selected_path": str(compiler), "identity": compiler_identity},
        "sdk_root": str(sdk),
        "compiler_flags": flags,
        "environment": environment,
        "commands": commands,
        "normalized_commands": {name: normalized_command(command, locations) for name, command in commands.items()},
        "toolchain_commands": {"sdk": sdk_command, "compiler": compiler_command, "identity": identity_command},
        "tools": {"arch": "/usr/bin/arch", "shell": "/bin/sh", "xcrun": "/usr/bin/xcrun", "cc": "/usr/bin/clang", "ld": "/usr/bin/clang", "ar": "/usr/bin/ar", "ranlib": "/usr/bin/ranlib", "make": "/usr/bin/make"},
        "source_archive": str(retained_archive.relative_to(prefix)),
        "source_root": "perl-" + VERSION,
        "configure_source": "perl-" + VERSION + "/Configure",
        "platform_hints_source": "perl-" + VERSION + "/hints/darwin.sh",
        "configuration": ["source/config.sh", "source/config.h"],
        "licenses": ["source/Artistic", "source/Copying"],
        "build_recipe": "source/" + recipe.name,
        "build_recipe_dependencies": ["source/runtime_sources.py"],
        "interpreter": "bin/perl",
        "excluded_extensions": ["DB_File", "GDBM_File", "NDBM_File", "ODBM_File"],
    }
    (prefix / "build-record.json").write_text(json.dumps(record, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print("Built private Perl " + VERSION + " for " + arguments.arch + " at " + str(prefix), flush=True)


def main():
    parser = argparse.ArgumentParser(description="Build a pinned, private, relocatable Perl runtime from source on macOS.")
    parser.add_argument("--archive", required=True, type=Path)
    parser.add_argument("--sha256", required=True)
    parser.add_argument("--work-dir", required=True, type=Path)
    parser.add_argument("--prefix", required=True, type=Path)
    parser.add_argument("--arch", required=True, choices=("arm64", "x86_64"))
    parser.add_argument("--jobs", type=positive_integer, default=4)
    parser.add_argument("--deployment-target", type=deployment_target, default="14.0")
    arguments = parser.parse_args()
    try:
        build(arguments)
    except subprocess.CalledProcessError as error:
        parser.exit(1, "Perl build failed with exit status " + str(error.returncode) + ": " + json.dumps(error.cmd)[:4096] + "\n")
    except (SourceError, OSError, ValueError, tarfile.TarError) as error:
        parser.exit(1, "Perl build failed: " + str(error) + "\n")


if __name__ == "__main__":
    main()
