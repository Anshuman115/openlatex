import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
from pathlib import Path

from runtime_sources import SourceError, extract_source, verify_source


SOURCES = (
    ("openssl", "3.5.9", "openssl-3.5.9.tar.gz", "603f5602e2eef00d77fbd429d34dcd5822bb301757a1bc9cdb24c670f1eb859a"),
    ("libxml2", "2.15.4", "libxml2-2.15.4.tar.xz", "98087fd181d9070724f3fbc65c7377db03038eb92bd882374daff44940138821"),
    ("libxslt", "1.1.45", "libxslt-1.1.45.tar.xz", "9acfe68419c4d06a45c550321b3212762d92f41465062ca4ea19e632ee5d216e"),
)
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


def safe_path(path):
    if re.fullmatch(r"[A-Za-z0-9_./+@:-]+", str(path)) is None:
        raise SourceError("Upstream build files require paths without whitespace or shell metacharacters: " + str(path))
    return path


def fresh_path(value):
    value = value.expanduser()
    if value.exists() or value.is_symlink():
        raise SourceError("Build destination already exists: " + str(value))
    return safe_path(value.resolve())


def normalized_command(command, locations):
    result = []
    for argument in command:
        for path, name in locations:
            argument = argument.replace(str(path), name)
        result.append(argument)
    return result


class BuildLog:
    def __init__(self, prefix, record, locations):
        self.prefix = prefix
        self.record = record
        self.locations = locations
        self.directory = prefix / "source/logs"
        self.directory.mkdir()
        self.save()

    def save(self):
        (self.prefix / "build-record.json").write_text(
            json.dumps(self.record, indent=2, sort_keys=True) + "\n", encoding="utf-8"
        )

    def run(self, name, command, directory, environment, capture=False):
        if not Path(command[0]).is_absolute():
            raise SourceError("Build commands must use absolute program paths.")
        logfile = self.directory / (str(len(self.record["commands"]) + 1).zfill(2) + "-" + name + ".log")
        entry = {
            "name": name,
            "argv": command,
            "normalized_argv": normalized_command(command, self.locations),
            "cwd": str(directory),
            "environment": dict(environment),
            "log": str(logfile.relative_to(self.prefix)),
            "status": "running",
        }
        self.record["commands"].append(entry)
        self.save()
        print("Running " + json.dumps(command), flush=True)
        output = []
        size = 0
        try:
            with logfile.open("x", encoding="utf-8") as log:
                log.write(json.dumps({"argv": command, "cwd": str(directory)}) + "\n")
                log.flush()
                with subprocess.Popen(
                    command, cwd=str(directory), env=environment,
                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                    text=True, encoding="utf-8", errors="replace",
                ) as process:
                    for line in process.stdout:
                        log.write(line)
                        log.flush()
                        sys.stdout.write(line)
                        sys.stdout.flush()
                        if capture:
                            size += len(line)
                            if size <= 65536:
                                output.append(line)
                    status = process.wait()
                entry["returncode"] = status
                if status:
                    raise subprocess.CalledProcessError(status, command)
            if capture and (not output or size > 65536):
                raise SourceError("Unexpected toolchain metadata from " + name)
            entry["status"] = "complete"
        except BaseException as error:
            entry["status"] = "failed"
            entry["error"] = str(error)
            raise
        finally:
            self.save()
        return "".join(output).strip() if capture else None


def owned_perl(path, arch):
    interpreter = safe_path(path.expanduser().resolve(strict=True))
    if not interpreter.is_file() or not os.access(interpreter, os.X_OK):
        raise SourceError("--perl must identify an executable owned Perl interpreter.")
    prefix = interpreter.parent.parent
    record_path = prefix / "build-record.json"
    record = json.loads(record_path.read_text(encoding="utf-8"))
    if (
        record.get("component") != "perl"
        or record.get("arch") != arch
        or record.get("interpreter") != "bin/perl"
        or interpreter != prefix / "bin/perl"
    ):
        raise SourceError("--perl must match an owned Perl build record for " + arch + ".")
    return interpreter, record_path, record


def require_files(prefix, names, executable=False):
    for name in names:
        path = prefix / name
        if not path.is_file() or path.stat().st_size == 0 or prefix not in path.resolve().parents:
            raise SourceError("Installation is missing a private nonempty file: " + str(path))
        if executable and not os.access(path, os.X_OK):
            raise SourceError("Installation is missing an executable config tool: " + str(path))


def retain_configuration(source, destination, filenames):
    for filename in filenames:
        shutil.copyfile(source / filename, destination / filename)


def check_xml_metadata(prefix):
    metadata = (prefix / "lib/pkgconfig/libxml-2.0.pc").read_text(encoding="utf-8")
    if re.search(r"^Version:\s*2\.15\.4\s*$", metadata, re.MULTILINE) is None:
        raise SourceError("Installed XML metadata does not identify the pinned source version 2.15.4.")
    # Upstream folds private dependencies into Libs for static-only installations.
    if not any(
        line.startswith(("Libs:", "Libs.private:")) and "-liconv" in line.split()
        for line in metadata.splitlines()
    ):
        raise SourceError("Upstream libxml2 static pkg-config metadata omits -liconv; report this to the source-build owner, do not patch or approve this prefix.")
    version_header = (prefix / "include/libxml2/libxml/xmlversion.h").read_text(encoding="utf-8")
    if re.search(r'^#define\s+LIBXML_DOTTED_VERSION\s+"2\.15\.4"\s*$', version_header, re.MULTILINE) is None:
        raise SourceError("Installed XML headers do not identify the pinned source version 2.15.4.")
    for name in ("libxslt", "libexslt"):
        text = (prefix / ("lib/pkgconfig/" + name + ".pc")).read_text(encoding="utf-8")
        if re.search(r"^Requires:\s*.*\blibxml-2\.0\b", text, re.MULTILINE) is None:
            raise SourceError(name + " pkg-config metadata lost the owned XML dependency.")
        if "Libs.private:" not in text:
            raise SourceError(name + " pkg-config metadata lost its static dependency field.")
        if name == "libexslt" and re.search(r"^Requires:.*\blibxslt\b", text, re.MULTILINE) is None:
            raise SourceError("libexslt pkg-config metadata lost the XSLT dependency.")


def build(arguments):
    if sys.platform != "darwin":
        raise SourceError("This recipe requires macOS and Apple's command-line developer tools.")
    work = fresh_path(arguments.work_dir)
    prefix = fresh_path(arguments.prefix)
    if work == prefix or work in prefix.parents or prefix in work.parents:
        raise SourceError("Work and install directories must be separate, non-overlapping fresh directories.")
    perl, perl_record_path, perl_record = owned_perl(arguments.perl, arguments.arch)
    if not arguments.pkg_config.is_absolute():
        raise SourceError("--pkg-config must be an absolute executable build-tool path.")
    pkg_config = safe_path(arguments.pkg_config.resolve(strict=True))
    if not pkg_config.is_file() or not os.access(pkg_config, os.X_OK):
        raise SourceError("--pkg-config must identify an executable build tool.")
    pkg_config_digest = hashlib.sha256()
    with pkg_config.open("rb") as tool:
        for block in iter(lambda: tool.read(1024 * 1024), b""):
            pkg_config_digest.update(block)
    sources_dir = arguments.sources_dir.expanduser().resolve(strict=True)
    archives = {}
    for name, version, filename, digest in SOURCES:
        archive = sources_dir / filename
        verify_source(archive, digest)
        archives[name] = archive

    work.mkdir(parents=True, exist_ok=False, mode=0o700)
    prefix.mkdir(parents=True, exist_ok=False, mode=0o700)
    provenance = prefix / "source"
    provenance.mkdir()
    (provenance / "archive").mkdir()
    home = work / "home"
    temporary = work / "tmp"
    tools = work / "build-tools"
    for path in (home, temporary, tools):
        path.mkdir()
    (tools / "perl").symlink_to(perl)
    (tools / "pkg-config").symlink_to(pkg_config)
    recipe = Path(__file__).resolve()
    shutil.copyfile(recipe, provenance / recipe.name)
    shutil.copyfile(recipe.with_name("runtime_sources.py"), provenance / "runtime_sources.py")
    shutil.copyfile(perl_record_path, provenance / "perl-build-record.json")
    environment = {
        "PATH": str(tools) + ":" + SYSTEM_PATH,
        "HOME": str(home),
        "TMPDIR": str(temporary),
        "LC_ALL": "C",
        "LANG": "C",
        "CONFIG_SITE": "/dev/null",
        "MACOSX_DEPLOYMENT_TARGET": arguments.deployment_target,
        "CC": "/usr/bin/clang",
        "CXX": "/usr/bin/clang++",
        "LD": "/usr/bin/ld",
        "AR": "/usr/bin/ar",
        "RANLIB": "/usr/bin/ranlib",
        "NM": "/usr/bin/nm",
        "STRIP": "/usr/bin/strip",
        "MAKE": "/usr/bin/make",
        "SHELL": "/bin/sh",
        "PERL": str(perl),
        "PKG_CONFIG": str(tools / "pkg-config"),
        "PKG_CONFIG_PATH": str(prefix / "lib/pkgconfig"),
        "PKG_CONFIG_LIBDIR": str(prefix / "lib/pkgconfig"),
        "PKG_CONFIG_SYSROOT_DIR": "",
        "XML_CATALOG_FILES": "",
    }
    record = {
        "component": "biber-native-prerequisites",
        "arch": arguments.arch,
        "deployment_target": arguments.deployment_target,
        "status": "building",
        "sources": [],
        "commands": [],
        "perl": {"interpreter": str(perl), "arch": perl_record["arch"], "build_record": "source/perl-build-record.json"},
        "build_recipe": "source/" + recipe.name,
        "build_recipe_dependencies": ["source/runtime_sources.py"],
        "pkg_config": {
            "policy": "explicit build-only tool; search restricted to the owned native prefix; owned XML config selected explicitly",
            "executable": str(pkg_config),
            "executable_sha256": pkg_config_digest.hexdigest(),
            "private_symlink": str(tools / "pkg-config"),
            "library_directory": str(prefix / "lib/pkgconfig"),
            "shipped": False,
        },
        "runtime_approval": False,
    }
    locations = [(prefix, "${PREFIX}"), (work, "${WORK}"), (perl.parent.parent, "${PERL_PREFIX}")]
    runner = BuildLog(prefix, record, locations)
    try:
        architecture = ["/usr/bin/arch", "-" + arguments.arch]
        sdk = safe_path(Path(runner.run("sdk", architecture + ["/usr/bin/xcrun", "--sdk", "macosx", "--show-sdk-path"], work, environment, capture=True)).resolve(strict=True))
        if not sdk.is_dir():
            raise SourceError("xcrun did not identify a macOS SDK directory.")
        locations.insert(0, (sdk, "${SDKROOT}"))
        environment["SDKROOT"] = str(sdk)
        compiler = runner.run("compiler-path", architecture + ["/usr/bin/xcrun", "--sdk", "macosx", "--find", "clang"], work, environment, capture=True)
        compiler_identity = runner.run("compiler-identity", architecture + ["/usr/bin/clang", "--version"], work, environment, capture=True)
        flags = "-arch " + arguments.arch + " -isysroot " + str(sdk) + " -mmacosx-version-min=" + arguments.deployment_target
        environment.update({
            "CFLAGS": "-O2 -fPIC " + flags,
            "CXXFLAGS": "-O2 -fPIC " + flags,
            "CPPFLAGS": flags,
            "LDFLAGS": flags,
        })
        record.update({
            "sdk_root": str(sdk),
            "compiler": {"driver": "/usr/bin/clang", "selected_path": compiler, "identity": compiler_identity},
            "compiler_flags": flags,
            "tools": {key: environment[key] for key in ("CC", "CXX", "LD", "AR", "RANLIB", "NM", "STRIP", "MAKE", "SHELL", "PERL", "PKG_CONFIG")},
        })
        sources = {}
        for name, version, filename, digest in SOURCES:
            retained = provenance / "archive" / filename
            shutil.copyfile(archives[name], retained)
            verify_source(retained, digest)
            extracted = extract_source(retained, work / (name + "-source"))
            source = extracted / (name + "-" + version)
            if list(extracted.iterdir()) != [source] or not source.is_dir():
                raise SourceError("Pinned source archive has an unexpected root: " + filename)
            sources[name] = source
            locations.insert(0, (source, "${" + name.upper() + "_SOURCE}"))
            audit = provenance / name
            audit.mkdir()
            licenses = ("LICENSE.txt", "AUTHORS.md", "README.md") if name == "openssl" else ("Copyright", "README.md")
            retain_configuration(source, audit, licenses)
            record["sources"].append({
                "component": name, "version": version, "archive_sha256": digest,
                "archive": str(retained.relative_to(prefix)), "source_root": source.name,
                "licenses_and_notices": [str((audit / filename).relative_to(prefix)) for filename in licenses],
            })
            runner.save()

        source = sources["openssl"]
        configure = architecture + [
            str(perl), str(source / "Configure"), "darwin64-" + arguments.arch + "-cc",
            "--prefix=" + str(prefix), "--openssldir=" + str(prefix / "ssl"), "--libdir=lib",
            "no-shared", "no-module", "no-legacy", "no-tests", "no-docs", "no-pinshared", "enable-pic",
        ]
        runner.run("openssl-configure", configure, source, environment)
        runner.run("openssl-build", architecture + ["/usr/bin/make", "-j" + str(arguments.jobs), "build_sw"], source, environment)
        runner.run("openssl-install", architecture + ["/usr/bin/make", "install_sw"], source, environment)
        retain_configuration(source, provenance / "openssl", ("Makefile", "configdata.pm"))
        require_files(prefix, ("lib/libssl.a", "lib/libcrypto.a", "include/openssl/ssl.h", "include/openssl/opensslv.h", "lib/pkgconfig/openssl.pc", "lib/pkgconfig/libssl.pc", "lib/pkgconfig/libcrypto.pc"))
        require_files(prefix, ("bin/openssl",), executable=True)

        source = sources["libxml2"]
        configure = architecture + [
            "/bin/sh", str(source / "configure"), "--prefix=" + str(prefix), "--libdir=" + str(prefix / "lib"),
            "--disable-maintainer-mode", "--disable-dependency-tracking", "--disable-shared", "--enable-static", "--with-pic",
            "--without-python", "--without-docs", "--without-http", "--without-zlib", "--without-icu",
            "--without-readline", "--without-history", "--without-modules", "--with-iconv",
        ]
        runner.run("libxml2-configure", configure, source, environment)
        runner.run("libxml2-headers-build", architecture + ["/usr/bin/make", "-C", str(source / "include"), "-j" + str(arguments.jobs)], source, environment)
        runner.run("libxml2-build", architecture + ["/usr/bin/make", "-j" + str(arguments.jobs), "all-am"], source, environment)
        runner.run("libxml2-headers-install", architecture + ["/usr/bin/make", "-C", str(source / "include"), "install"], source, environment)
        runner.run("libxml2-install", architecture + ["/usr/bin/make", "install-am"], source, environment)
        retain_configuration(source, provenance / "libxml2", ("Makefile", "config.h", "config.log", "libxml-2.0.pc", "xml2-config"))
        require_files(prefix, ("lib/libxml2.a", "include/libxml2/libxml/parser.h", "include/libxml2/libxml/xmlversion.h", "lib/pkgconfig/libxml-2.0.pc"))
        require_files(prefix, ("bin/xml2-config",), executable=True)

        source = sources["libxslt"]
        xslt_environment = dict(environment, XML_CONFIG=str(prefix / "bin/xml2-config"))
        configure = architecture + [
            "/bin/sh", str(source / "configure"), "--prefix=" + str(prefix), "--libdir=" + str(prefix / "lib"),
            "--disable-maintainer-mode", "--disable-dependency-tracking", "--disable-shared", "--enable-static", "--with-pic",
            "--without-python", "--without-crypto", "--without-plugins", "--with-libxml-prefix=" + str(prefix),
        ]
        runner.run("libxslt-configure", configure, source, xslt_environment)
        runner.run("libxslt-config-build", architecture + ["/usr/bin/make", "all-am"], source, xslt_environment)
        for subdirectory in ("libxslt", "libexslt", "xsltproc"):
            runner.run(subdirectory + "-build", architecture + ["/usr/bin/make", "-C", str(source / subdirectory), "-j" + str(arguments.jobs)], source, xslt_environment)
        for subdirectory in ("libxslt", "libexslt", "xsltproc"):
            runner.run(subdirectory + "-install", architecture + ["/usr/bin/make", "-C", str(source / subdirectory), "install"], source, xslt_environment)
        runner.run("libxslt-config-install", architecture + ["/usr/bin/make", "install-am"], source, xslt_environment)
        retain_configuration(source, provenance / "libxslt", ("Makefile", "config.h", "config.log", "libxslt.pc", "libexslt.pc", "xslt-config"))
        require_files(prefix, ("lib/libxslt.a", "lib/libexslt.a", "include/libxslt/xslt.h", "include/libexslt/exslt.h", "lib/pkgconfig/libxslt.pc", "lib/pkgconfig/libexslt.pc"))
        require_files(prefix, ("bin/xslt-config",), executable=True)
        check_xml_metadata(prefix)
        unexpected = [str(path.relative_to(prefix)) for path in (prefix / "lib").rglob("*") if path.suffix in (".dylib", ".so")]
        if unexpected:
            raise SourceError("Static-only prefix contains unexpected shared libraries: " + ", ".join(unexpected))
        record["static_metadata"] = {"libxml2": "Upstream folds -liconv and other private dependencies into Libs for static-only builds.", "libxslt": "Requires libxml-2.0; upstream Libs.private retained.", "libexslt": "Requires libxml-2.0 and libxslt; upstream Libs.private retained."}
        record["status"] = "complete"
    except BaseException as error:
        record["status"] = "failed"
        record["error"] = str(error)
        raise
    finally:
        runner.save()
    print("Built private Biber native prerequisites for " + arguments.arch + " at " + str(prefix), flush=True)


def main():
    parser = argparse.ArgumentParser(description="Build pinned private static OpenSSL, libxml2 and libxslt dependencies for an owned macOS Perl runtime.")
    parser.add_argument("--sources-dir", required=True, type=Path)
    parser.add_argument("--perl", required=True, type=Path)
    parser.add_argument("--pkg-config", required=True, type=Path)
    parser.add_argument("--work-dir", required=True, type=Path)
    parser.add_argument("--prefix", required=True, type=Path)
    parser.add_argument("--arch", required=True, choices=("arm64", "x86_64"))
    parser.add_argument("--jobs", type=positive_integer, default=2)
    parser.add_argument("--deployment-target", type=deployment_target, default="14.0")
    arguments = parser.parse_args()
    previous_umask = os.umask(0o077)
    try:
        build(arguments)
    except subprocess.CalledProcessError as error:
        parser.exit(1, "Biber native build failed with exit status " + str(error.returncode) + ": " + json.dumps(error.cmd)[:4096] + "\n")
    except (SourceError, OSError, ValueError, tarfile.TarError) as error:
        parser.exit(1, "Biber native build failed: " + str(error) + "\n")
    finally:
        os.umask(previous_umask)


if __name__ == "__main__":
    main()
