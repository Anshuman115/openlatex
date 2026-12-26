from contextlib import contextmanager
import fcntl
import stat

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

from lock_biber_runtime import LockError, distribution_order
from runtime_sources import SourceError, extract_source, verify_source


BIBER_VERSION = "2.22"
PERL_VERSION = "5.44.0"
DEPLOYMENT_TARGET = "14.0"
SYSTEM_PATH = "/usr/bin:/bin:/usr/sbin:/sbin"
HOST_PREFIXES = ("/opt/homebrew", "/usr/local", "/opt/local")
PROVENANCE = Path("source/biber-dependencies")

CONFIG_CODE = r'''
use Config;
use JSON::PP;
my @keys = qw(
  version archname installstyle installprefix installprivlib installarchlib
  installbin installscript installsitelib installsitearch installsitebin
  installsitescript installsiteman1dir installsiteman3dir installvendorlib
  installvendorarch installvendorbin installvendorscript ccflags ldflags
  lddlflags ccdlflags cc ld ar ranlib make startperl
);
my %config = map { $_ => $Config{$_} } @keys;
print encode_json({ version => "$^V", config => \%config, inc => [@INC] });
'''

CORE_CODE = r'''
use Module::CoreList;
use JSON::PP;
my $inventory = $Module::CoreList::version{$]};
die "No core module inventory for this Perl\n" unless $inventory;
my %modules = map { $_ => (defined $inventory->{$_} ? "$inventory->{$_}" : "0") } keys %$inventory;
print encode_json(\%modules);
'''

CHECK_CODE = r'''
use JSON::PP;
use CPAN::Meta::Requirements;
my $pairs = decode_json(do { local $/; <STDIN> });
my @result;
for my $pair (@$pairs) {
  my ($have, $requirement) = @$pair;
  my $accepted = 0;
  my $requirements = CPAN::Meta::Requirements->new;
  if (eval { $requirements->add_string_requirement("target", $requirement); 1 }) {
    $accepted = $requirements->accepts_module("target", $have) ? 1 : 0;
  }
  push @result, $accepted;
}
print encode_json(\@result);
'''

INSTALLED_CODE = r'''
use Module::Metadata;
use JSON::PP;
my $modules = decode_json(do { local $/; <STDIN> });
my %versions;
for my $module (@$modules) {
  my $metadata = eval { Module::Metadata->new_from_module($module) };
  next unless $metadata;
  my $version = $metadata->version;
  $versions{$module} = defined $version ? "$version" : "0";
}
print encode_json(\%versions);
'''

PERL_INC_CODE = r'''
print join("\n", @INC);
'''

BIBER_MODULE_CODE = r'''
use JSON::PP;
require Biber::Config;
print encode_json({ version => "$Biber::Config::VERSION", module => $INC{"Biber/Config.pm"} });
'''


def positive_integer(value):
    try:
        result = int(value)
    except ValueError:
        raise argparse.ArgumentTypeError("Jobs must be a positive integer.")
    if result < 1:
        raise argparse.ArgumentTypeError("Jobs must be a positive integer.")
    return result


def safe_path(path):
    text = str(path)
    if re.fullmatch(r"[A-Za-z0-9_./+@:-]+", text) is None:
        raise SourceError("Build paths must not contain whitespace or shell metacharacters: " + text)
    return Path(text)


def fresh_path(value):
    path = safe_path(value.expanduser().resolve())
    if path.exists() or path.is_symlink():
        raise SourceError("Build destination already exists: " + str(path))
    return path


def existing_directory(value):
    path = value.expanduser().resolve(strict=True)
    if not path.is_dir():
        raise SourceError("Expected a directory: " + str(path))
    return safe_path(path)


def existing_file(value):
    path = value.expanduser().resolve(strict=True)
    if not path.is_file():
        raise SourceError("Expected a file: " + str(path))
    return safe_path(path)


def existing_executable(value):
    raw = value.expanduser()
    if not raw.is_absolute():
        raise SourceError("--pkg-config must be an explicit absolute path to a build-only executable.")
    path = raw.resolve(strict=True)
    if not path.is_file() or not os.access(path, os.X_OK):
        raise SourceError("--pkg-config must identify an executable file: " + str(path))
    return safe_path(path)


def is_within(path, root):
    try:
        Path(path).resolve(strict=False).relative_to(Path(root).resolve(strict=False))
        return True
    except (ValueError, OSError):
        return False


def overlapping(left, right):
    return is_within(left, right) or is_within(right, left)


def normalized_perl_version(value):
    return value[1:] if value.startswith("v") else value


def sha256_file(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def host_tool_architectures(path):
    try:
        result = subprocess.run(
            ["/usr/bin/lipo", "-archs", str(path)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
    except OSError:
        return None
    if result.returncode != 0:
        return None
    value = result.stdout.strip()
    return value or None


def normalized_command(command, locations):
    result = []
    for argument in command:
        for path, name in locations:
            argument = argument.replace(str(path), name)
        result.append(argument)
    return result


def arch_command(arch, *command):
    return ["/usr/bin/arch", "-" + arch] + [str(part) for part in command]


def require_private_file(prefix, relative, executable=False):
    path = prefix / relative
    if not path.is_file() or path.stat().st_size == 0:
        raise SourceError("Private prefix is missing a nonempty file: " + str(path))
    if not is_within(path, prefix):
        raise SourceError("Private prefix file resolves outside the prefix: " + str(path))
    if executable and not os.access(path, os.X_OK):
        raise SourceError("Private prefix file is not executable: " + str(path))
    return path


def is_retained_notice(name):
    lower = name.lower()
    if lower in ("meta.json", "meta.yml"):
        return True
    if lower.endswith(".pod") or lower.endswith(".readme"):
        return True
    return lower.startswith(("license", "licence", "copying", "copyright", "artistic", "readme", "changes"))


class BuildLog:
    def __init__(self, prefix, work, record, locations):
        self.prefix = prefix
        self.work = work
        self.record = record
        self.locations = locations
        self.directory = work / "logs"
        self.directory.mkdir(parents=True, exist_ok=False)
        self.save()

    def save(self):
        destination = self.prefix / PROVENANCE / "build-record.json"
        temporary = destination.with_name(destination.name + ".part")
        temporary.write_text(json.dumps(self.record, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        os.replace(temporary, destination)

    def begin(self, name, command, directory, component=None):
        if not Path(command[0]).is_absolute():
            raise SourceError("Build commands must use absolute program paths.")
        logfile = self.directory / (str(len(self.record["commands"]) + 1).zfill(3) + "-" + name + ".log")
        entry = {
            "name": name,
            "component": component,
            "argv": [str(part) for part in command],
            "normalized_argv": normalized_command(command, sorted(self.locations, key=lambda item: len(str(item[0])), reverse=True)),
            "cwd": str(directory),
            "log": str(logfile.relative_to(self.work)),
            "status": "running",
        }
        self.record["commands"].append(entry)
        self.save()
        print("Running " + json.dumps([str(part) for part in command]), flush=True)
        return entry, logfile

    def run(self, name, command, directory, environment, capture=False, component=None):
        entry, logfile = self.begin(name, command, directory, component)
        output = []
        size = 0
        try:
            with logfile.open("x", encoding="utf-8") as log:
                log.write(json.dumps({"argv": [str(part) for part in command], "cwd": str(directory)}) + "\n")
                log.flush()
                with subprocess.Popen(
                    [str(part) for part in command],
                    cwd=str(directory),
                    env=environment,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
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
                entry["status"] = "failed"
                entry["error"] = "exit status " + str(status)
                self.save()
                raise subprocess.CalledProcessError(status, [str(part) for part in command])
            if capture and (not output or size > 65536):
                entry["status"] = "failed"
                entry["error"] = "unexpected or excessive command output"
                self.save()
                raise SourceError("Unexpected tool output from " + name)
            entry["status"] = "complete"
        except BaseException as error:
            entry["status"] = "failed"
            entry["error"] = str(error)
            self.save()
            raise
        finally:
            if entry["status"] == "complete":
                self.save()
        return "".join(output).strip() if capture else None

    def capture_json(self, name, command, directory, environment, payload, component=None):
        entry, logfile = self.begin(name, command, directory, component)
        try:
            result = subprocess.run(
                [str(part) for part in command],
                cwd=str(directory),
                env=environment,
                input=payload,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                encoding="utf-8",
                errors="replace",
            )
            with logfile.open("x", encoding="utf-8") as log:
                log.write(json.dumps({"argv": [str(part) for part in command], "cwd": str(directory)}) + "\n")
                log.write("stdin: " + payload + "\n")
                log.write(result.stdout)
                log.write(result.stderr)
            entry["returncode"] = result.returncode
            if result.returncode:
                sys.stderr.write(result.stderr)
                entry["status"] = "failed"
                entry["error"] = result.stderr.strip()[:4096]
                self.save()
                raise subprocess.CalledProcessError(result.returncode, [str(part) for part in command], output=result.stdout, stderr=result.stderr)
            try:
                value = json.loads(result.stdout)
            except ValueError as error:
                entry["status"] = "failed"
                entry["error"] = "invalid JSON output: " + str(error)
                self.save()
                raise SourceError("Tool output from " + name + " is not valid JSON: " + result.stdout[:1024])
            entry["status"] = "complete"
            self.save()
            return value
        except BaseException as error:
            if entry["status"] != "failed":
                entry["status"] = "failed"
                entry["error"] = str(error)
                self.save()
            raise


def load_lock(path, biber_sha256):
    lock = json.loads(path.read_text(encoding="utf-8"))
    if lock.get("schemaVersion") != 1:
        raise LockError("Only schemaVersion 1 of the frozen Biber source lock is accepted.")
    if lock.get("biberVersion") != BIBER_VERSION:
        raise LockError("Only the audited Biber " + BIBER_VERSION + " source lock is accepted.")
    if normalized_perl_version(str(lock.get("perlVersion", ""))) != PERL_VERSION:
        raise LockError("The frozen lock was not resolved for Perl " + PERL_VERSION + ".")
    if lock.get("biberSourceSha256") != biber_sha256:
        raise LockError("The supplied Biber SHA-256 does not match the frozen lock.")
    distributions = lock.get("distributions")
    if not isinstance(distributions, dict) or not distributions:
        raise LockError("The lock has no distribution records.")
    for name, record in distributions.items():
        if not isinstance(name, str) or not isinstance(record, dict):
            raise LockError("The lock contains a malformed distribution record.")
        if record.get("distribution") != name:
            raise LockError("Distribution key and record disagree: " + name)
        archive = record.get("archive")
        if (
            not isinstance(archive, str)
            or not archive
            or Path(archive).name != archive
            or "/" in archive
            or "\\" in archive
            or archive in (".", "..")
        ):
            raise LockError("Distribution archive must be a basename only: " + str(archive))
        digest = record.get("sha256")
        if not isinstance(digest, str) or re.fullmatch(r"[0-9a-f]{64}", digest) is None:
            raise LockError("Distribution is missing a pinned SHA-256: " + name)
        if not isinstance(record.get("version"), str):
            raise LockError("Distribution is missing a version: " + name)
        if not isinstance(record.get("license"), list):
            raise LockError("Distribution is missing license metadata: " + name)
        dependencies = record.get("dependencies")
        if not isinstance(dependencies, list) or any(not isinstance(item, str) for item in dependencies):
            raise LockError("Distribution has malformed dependency metadata: " + name)
        if not isinstance(record.get("module_requirements"), list):
            raise LockError("Distribution has malformed module requirements: " + name)
        dynamic_config = record.get("dynamic_config")
        if not (
            isinstance(dynamic_config, bool)
            or (isinstance(dynamic_config, int) and dynamic_config in (0, 1))
            or (isinstance(dynamic_config, str) and dynamic_config in ("0", "1"))
        ):
            raise LockError(
                "Distribution has malformed dynamic-config metadata (expected a CPAN::Meta boolean, 0/1, or the string \"0\"/\"1\"): " + name
            )
    order = distribution_order(distributions)
    if lock.get("buildOrder") != order:
        raise LockError("The frozen build order does not match the dependency closure.")
    modules = lock.get("modules")
    if not isinstance(modules, dict) or not modules:
        raise LockError("The lock has no resolved module records.")
    for module, entry in modules.items():
        if (
            not isinstance(module, str)
            or not isinstance(entry, dict)
            or entry.get("distribution") not in distributions
            or not isinstance(entry.get("version"), str)
        ):
            raise LockError("The lock contains a malformed module record: " + str(module))
    return lock, order


def verify_distribution_archives(lock, order, source_cache):
    archives = {}
    for name in order:
        record = lock["distributions"][name]
        archive = source_cache / record["archive"]
        if not archive.is_file():
            raise SourceError("Frozen source archive is missing from the source cache: " + str(archive))
        verify_source(archive, record["sha256"])
        archives[name] = archive
    return archives


def perl_build_record(prefix, arch):
    record_path = prefix / "build-record.json"
    if not record_path.is_file():
        raise SourceError("The owned Perl prefix has no build-record.json: " + str(prefix))
    record = json.loads(record_path.read_text(encoding="utf-8"))
    if (
        record.get("component") != "perl"
        or record.get("version") != PERL_VERSION
        or record.get("arch") != arch
        or record.get("interpreter") != "bin/perl"
    ):
        raise SourceError("The Perl prefix build record does not describe an owned Perl " + PERL_VERSION + " " + arch + " runtime.")
    interpreter = prefix / "bin/perl"
    if not interpreter.is_file() or not os.access(interpreter, os.X_OK):
        raise SourceError("The owned Perl prefix has no executable bin/perl.")
    resolved = interpreter.resolve(strict=True)
    if not is_within(resolved, prefix):
        raise SourceError("bin/perl resolves outside the owned Perl prefix.")
    return record, interpreter


def native_static_preflight(prefix):
    for relative in (
        "lib/libssl.a",
        "lib/libcrypto.a",
        "lib/libxml2.a",
        "lib/libxslt.a",
        "lib/libexslt.a",
        "include/openssl/ssl.h",
        "include/libxml2/libxml/parser.h",
        "include/libxml2/libxml/xmlversion.h",
        "include/libxslt/xslt.h",
        "include/libexslt/exslt.h",
    ):
        require_private_file(prefix, relative)
    for relative in ("include/openssl", "include/libxml2", "lib/pkgconfig"):
        path = prefix / relative
        if not path.is_dir() or not is_within(path, prefix):
            raise SourceError("Native prefix is missing directory: " + str(path))
    for relative in ("bin/openssl", "bin/xml2-config", "bin/xslt-config"):
        require_private_file(prefix, relative, executable=True)
    metadata = sorted(path.name for path in (prefix / "lib/pkgconfig").glob("*.pc") if path.is_file())
    for required in ("libxml-2.0.pc", "libxslt.pc", "libexslt.pc"):
        if required not in metadata:
            raise SourceError("Native prefix is missing pkg-config metadata: " + required)
    return metadata


def check_host_flags(text, native, sdk, label):
    sdk_root = Path(sdk)
    for token in text.split():
        if any(host in token for host in HOST_PREFIXES):
            raise SourceError(label + " references a host or Homebrew path: " + token)
        if not token.startswith(("-I", "-L")):
            continue
        value = token[2:]
        if not value:
            continue
        path = Path(value)
        if not path.is_absolute():
            raise SourceError(label + " uses a non-absolute include or library path: " + token)
        resolved = path.resolve(strict=False)
        if is_within(resolved, native):
            continue
        if resolved in (Path("/usr/lib"), Path("/usr/include")) or is_within(resolved, sdk_root):
            continue
        raise SourceError(label + " references a non-owned include or library path: " + token)


def has_flag_pair(text, flag, value):
    parts = text.split()
    return any(parts[index] == flag and index + 1 < len(parts) and parts[index + 1] == value for index in range(len(parts)))


def perl_runtime_preflight(perl, record, work, environment, runner, arch, prefix):
    architectures = runner.run("perl-architecture", ["/usr/bin/lipo", "-archs", str(perl)], work, environment, capture=True)
    if arch not in architectures.split():
        raise SourceError("The owned Perl interpreter does not contain the requested " + arch + " architecture.")
    information = runner.capture_json(
        "perl-configuration",
        arch_command(arch, perl, "-MConfig", "-MJSON::PP", "-e", CONFIG_CODE),
        work,
        environment,
        "",
    )
    core = runner.capture_json(
        "perl-core-inventory",
        arch_command(arch, perl, "-MModule::CoreList", "-MJSON::PP", "-e", CORE_CODE),
        work,
        environment,
        "",
    )
    if normalized_perl_version(str(information.get("version"))) != PERL_VERSION:
        raise SourceError("The owned Perl interpreter does not report version " + PERL_VERSION + ".")
    if record.get("version") != PERL_VERSION:
        raise SourceError("The Perl build record version does not match the pinned runtime.")
    config = information.get("config")
    if not isinstance(config, dict):
        raise SourceError("The owned Perl configuration could not be read.")
    if config.get("installstyle") != "lib/perl5":
        raise SourceError("The owned Perl was not installed with the expected private lib/perl5 layout.")
    for key in ("installsitelib", "installsitearch", "installsitebin", "installsitescript", "installarchlib", "installprivlib", "installbin", "installscript"):
        value = config.get(key)
        if not value or not is_within(value, prefix):
            raise SourceError("Perl " + key + " is not inside the private prefix: " + str(value))
    for key in ("installvendorlib", "installvendorarch", "installvendorbin", "installvendorscript"):
        if config.get(key):
            raise SourceError("The owned Perl unexpectedly defines a vendor install path: " + key)
    for key in ("installsiteman1dir", "installsiteman3dir"):
        if config.get(key) and not is_within(config[key], prefix):
            raise SourceError("Perl " + key + " is outside the private prefix.")
    required = [("-arch", arch), ("-isysroot", str(Path(environment["SDKROOT"]))), ("-mmacosx-version-min", DEPLOYMENT_TARGET)]
    for key in ("ccflags", "lddlflags"):
        text = config.get(key)
        if not isinstance(text, str):
            raise SourceError("Perl " + key + " is missing from the private configuration.")
        for flag, value in required:
            if flag == "-mmacosx-version-min":
                if "-mmacosx-version-min=" + value not in text.split():
                    raise SourceError("Perl " + key + " does not target macOS " + DEPLOYMENT_TARGET + ".")
            elif not has_flag_pair(text, flag, value):
                raise SourceError("Perl " + key + " does not use the expected " + flag + " " + value + " flag.")
    if "-bundle" not in config.get("lddlflags", "").split() or "dynamic_lookup" not in config.get("lddlflags", ""):
        raise SourceError("Perl lddlflags do not describe macOS XS bundle linkage.")
    inc = information.get("inc")
    if not isinstance(inc, list) or not inc:
        raise SourceError("The owned Perl reported no module search path.")
    for entry in inc:
        if not isinstance(entry, str) or entry in ("", "."):
            raise SourceError("The owned Perl module search path contains a relative entry: " + str(entry))
        if not is_within(entry, prefix):
            raise SourceError("The owned Perl module search path contains a non-private entry: " + entry)
    if not isinstance(core, dict) or not core:
        raise SourceError("The owned Perl reported no core module inventory.")
    return {
        "version": information.get("version"),
        "config": {key: config.get(key) for key in sorted(config)},
        "sitelib": config["installsitelib"],
        "sitearch": config["installsitearch"],
        "core": core,
    }


def native_runtime_preflight(prefix, work, environment, runner, arch, sdk):
    xml_version = runner.run("xml2-config-version", arch_command(arch, prefix / "bin/xml2-config", "--version"), work, environment, capture=True)
    xml_cflags = runner.run("xml2-config-cflags", arch_command(arch, prefix / "bin/xml2-config", "--cflags"), work, environment, capture=True)
    xml_libs = runner.run("xml2-config-libs", arch_command(arch, prefix / "bin/xml2-config", "--libs"), work, environment, capture=True)
    xslt_version = runner.run("xslt-config-version", arch_command(arch, prefix / "bin/xslt-config", "--version"), work, environment, capture=True)
    xslt_cflags = runner.run("xslt-config-cflags", arch_command(arch, prefix / "bin/xslt-config", "--cflags"), work, environment, capture=True)
    xslt_libs = runner.run("xslt-config-libs", arch_command(arch, prefix / "bin/xslt-config", "--libs"), work, environment, capture=True)
    for label, flags in (
        ("xml2-config --cflags", xml_cflags),
        ("xml2-config --libs", xml_libs),
        ("xslt-config --cflags", xslt_cflags),
        ("xslt-config --libs", xslt_libs),
    ):
        check_host_flags(flags, prefix, sdk, label)
    if "-lxml2" not in xml_libs.split():
        raise SourceError("xml2-config does not report the owned libxml2 archive.")
    if "-lxslt" not in xslt_libs.split():
        raise SourceError("xslt-config does not report the owned libxslt archive.")

    def query(name, *arguments):
        return runner.run(
            "pkg-config-" + name,
            [environment["PKG_CONFIG"], *arguments],
            work,
            environment,
            capture=True,
        )

    versions = {
        "libxml2": query("libxml2-version", "--modversion", "libxml-2.0"),
        "libxslt": query("libxslt-version", "--modversion", "libxslt"),
        "libexslt": query("libexslt-version", "--modversion", "libexslt"),
    }
    xml_cflags_pc = query("libxml2-cflags", "--cflags", "libxml-2.0")
    xml_libs_pc = query("libxml2-static-libs", "--static", "--libs", "libxml-2.0")
    xslt_cflags_pc = query("libxslt-cflags", "--cflags", "libxslt")
    xslt_libs_pc = query("libxslt-static-libs", "--static", "--libs", "libxslt")
    exslt_libs_pc = query("libexslt-static-libs", "--static", "--libs", "libexslt")
    for label, flags in (
        ("pkg-config libxml-2.0 --cflags", xml_cflags_pc),
        ("pkg-config libxml-2.0 --static --libs", xml_libs_pc),
        ("pkg-config libxslt --cflags", xslt_cflags_pc),
        ("pkg-config libxslt --static --libs", xslt_libs_pc),
        ("pkg-config libexslt --static --libs", exslt_libs_pc),
    ):
        check_host_flags(flags, prefix, sdk, label)
    if "-lxml2" not in xml_libs_pc.split():
        raise SourceError("Owned libxml-2.0 pkg-config metadata omits -lxml2.")
    if "-lxslt" not in xslt_libs_pc.split():
        raise SourceError("Owned libxslt pkg-config metadata omits -lxslt.")
    exslt_parts = exslt_libs_pc.split()
    for library in ("-lexslt", "-lxslt", "-lxml2"):
        if library not in exslt_parts:
            raise SourceError("Owned libexslt pkg-config metadata omits " + library + ".")
    if not any(token.startswith("-I") for token in xslt_cflags_pc.split()):
        raise SourceError("Owned libxslt pkg-config metadata has no include path.")
    return {
        "config_scripts": {
            "xml2-config": {"version": xml_version, "cflags": xml_cflags, "libs": xml_libs},
            "xslt-config": {"version": xslt_version, "cflags": xslt_cflags, "libs": xslt_libs},
        },
        "pkg_config": {
            "versions": versions,
            "libxml2": {"cflags": xml_cflags_pc, "static_libs": xml_libs_pc},
            "libxslt": {"cflags": xslt_cflags_pc, "static_libs": xslt_libs_pc},
            "libexslt": {"static_libs": exslt_libs_pc},
        },
        "xslt_build_flags": {"cflags": xslt_cflags_pc, "libs": exslt_libs_pc},
    }


def retain_archive(prefix, archive, digest):
    destination = prefix / PROVENANCE / "archives" / archive.name
    if destination.is_symlink():
        raise SourceError("Retained source archive path must not be a symlink: " + str(destination))
    if destination.exists():
        if not destination.is_file():
            raise SourceError("Retained source archive path is not a regular file: " + str(destination))
        verify_source(destination, digest)
        return destination
    temporary = destination.with_name(destination.name + ".part")
    shutil.copyfile(archive, temporary)
    verify_source(temporary, digest)
    os.replace(temporary, destination)
    return destination


def retain_notices(prefix, name, source_root):
    destination = prefix / PROVENANCE / "components" / name
    destination.mkdir(parents=True, exist_ok=True)
    retained = []
    for entry in sorted(source_root.iterdir(), key=lambda item: item.name):
        if entry.is_symlink() or not entry.is_file() or not is_retained_notice(entry.name):
            continue
        shutil.copyfile(entry, destination / entry.name)
        retained.append(str((destination / entry.name).relative_to(prefix)))
    return retained


def extract_distribution(archive, destination):
    extracted = extract_source(archive, destination)
    children = sorted(extracted.iterdir(), key=lambda item: item.name)
    if len(children) != 1 or not children[0].is_dir() or children[0].is_symlink():
        raise SourceError("Pinned source archive must contain exactly one source root: " + str(archive))
    return children[0]


def supported_environment_checks(name, source):
    checks = {}
    if name == "Net-SSLeay":
        text = (source / "Makefile.PL").read_text(encoding="utf-8")
        if "OPENSSL_PREFIX" not in text:
            raise SourceError("Locked Net-SSLeay no longer supports the OPENSSL_PREFIX build setting.")
        checks["OPENSSL_PREFIX"] = "locked Makefile.PL reads OPENSSL_PREFIX"
    if name == "Alien-Build":
        text = (source / "lib/Alien/Build.pm").read_text(encoding="utf-8")
        for setting in ("ALIEN_INSTALL_TYPE", "ALIEN_INSTALL_NETWORK"):
            if setting not in text:
                raise SourceError("Locked Alien::Build no longer supports " + setting + ".")
            checks[setting] = "locked Alien::Build reads " + setting
        negotiate = (source / "lib/Alien/Build/Plugin/PkgConfig/Negotiate.pm").read_text(encoding="utf-8")
        if "ALIEN_BUILD_PKG_CONFIG" not in negotiate:
            raise SourceError("Locked Alien::Build no longer supports ALIEN_BUILD_PKG_CONFIG.")
        checks["ALIEN_BUILD_PKG_CONFIG"] = "locked Alien::Build selects the pkg-config implementation explicitly"
    if name == "XML-LibXML":
        text = (source / "Makefile.PL").read_text(encoding="utf-8")
        if "Alien::Libxml2" not in text:
            raise SourceError("Locked XML::LibXML no longer obtains libxml2 through Alien::Libxml2.")
        checks["libxml2"] = "Alien::Libxml2 system probe"
    if name == "XML-LibXSLT":
        text = (source / "Makefile.PL").read_text(encoding="utf-8")
        if "HAVE_USER_DEFINED" not in text or "-lxslt" not in text:
            raise SourceError("Locked XML::LibXSLT no longer supports explicit INC and LIBS values.")
        checks["INC/LIBS"] = "locked Makefile.PL honours user-defined INC and LIBS"
    if name == "Alien-Libxml2":
        text = (source / "Makefile.PL").read_text(encoding="utf-8")
        if "Alien::Build::MM" not in text:
            raise SourceError("Locked Alien::Libxml2 no longer uses Alien::Build::MM.")
        checks["Alien::Build::MM"] = "system install type and network disabled by build environment"
    return checks


def installed_versions(modules, work, environment, runner, arch):
    return runner.capture_json(
        "installed-module-versions",
        arch_command(arch, environment["PERL"], "-MModule::Metadata", "-MJSON::PP", "-e", INSTALLED_CODE),
        work,
        environment,
        json.dumps(sorted(set(modules))),
    )


def check_requirements(pairs, work, environment, runner, arch):
    return runner.capture_json(
        "requirement-check",
        arch_command(arch, environment["PERL"], "-MJSON::PP", "-MCPAN::Meta::Requirements", "-e", CHECK_CODE),
        work,
        environment,
        json.dumps(pairs),
    )


def check_metadata(source, lock, perl_information, work, environment, runner, arch):
    metadata_path = source / "MYMETA.json"
    if not metadata_path.is_file():
        raise SourceError("Configure step did not produce MYMETA.json in " + str(source))
    metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
    prereqs = metadata.get("prereqs", {})
    if not isinstance(prereqs, dict):
        raise SourceError("MYMETA.json has malformed prereqs metadata in " + str(source))
    requirements = {}
    for phase in ("configure", "build", "runtime"):
        block = prereqs.get(phase, {})
        if not isinstance(block, dict):
            raise SourceError("MYMETA.json has malformed " + phase + " requirements in " + str(source))
        requires = block.get("requires", {}) or {}
        if not isinstance(requires, dict):
            raise SourceError("MYMETA.json has malformed " + phase + " requires in " + str(source))
        for module, version in requires.items():
            if not isinstance(module, str) or not module or not isinstance(version, (str, int, float, bool)):
                raise SourceError("MYMETA.json contains a malformed requirement in " + str(source))
            requirements.setdefault(module, []).append((phase, str(version)))
    resolved = {}
    unknown = []
    for module in requirements:
        if module == "perl":
            resolved[module] = perl_information["version"]
        elif module in lock["modules"]:
            resolved[module] = lock["modules"][module]["version"]
        elif module in perl_information["core"]:
            resolved[module] = perl_information["core"][module]
        else:
            unknown.append(module)
    dynamic = []
    if unknown:
        installed = installed_versions(unknown, work, environment, runner, arch)
        for module in sorted(unknown):
            have = installed.get(module)
            if not isinstance(have, str):
                detail = ", ".join(phase + " " + version for phase, version in requirements[module])
                raise SourceError(
                    "MYMETA.json requires undeclared module " + module + " (" + detail + "), which is not installed or present in the frozen lock; update the lock instead of fetching it."
                )
            resolved[module] = have
            dynamic.append({"module": module, "version": have, "requirements": [phase + " " + version for phase, version in requirements[module]]})
    pairs = []
    labels = []
    for module in sorted(requirements):
        for phase, requirement in requirements[module]:
            pairs.append([resolved[module], requirement])
            labels.append((module, phase, requirement, resolved[module]))
    accepted = check_requirements(pairs, work, environment, runner, arch)
    if not isinstance(accepted, list) or len(accepted) != len(labels):
        raise SourceError("Requirement checker returned an unexpected result count.")
    for label, ok in zip(labels, accepted):
        if ok != 1:
            module, phase, requirement, have = label
            raise SourceError(
                "MYMETA.json " + phase + " requirement " + module + " " + requirement + " is not satisfied by " + have + "; update the frozen lock instead of resolving it during the build."
            )
    return {
        "requirements": len(labels),
        "modules": len(requirements),
        "dynamic_dependencies": dynamic,
    }


def build_component(runner, index, name, lock, archive, work, environment, perl, arch, jobs, prefix, xsl_flags, perl_information):
    record = lock["distributions"][name]
    retained = retain_archive(prefix, archive, record["sha256"])
    source = extract_distribution(retained, work / "extracted" / (str(index).zfill(3) + "-" + name))
    notices = retain_notices(prefix, name, source)
    build_system = "Build.PL" if (source / "Build.PL").is_file() else "Makefile.PL"
    if not (source / build_system).is_file():
        raise SourceError("Distribution has no supported build script: " + name)
    environment_support = supported_environment_checks(name, source)
    native_linkage = {
        "Net-SSLeay": "statically links owned libssl.a and libcrypto.a selected through OPENSSL_PREFIX",
        "XML-LibXML": "statically links owned libxml2.a through the Alien::Libxml2 system probe",
        "XML-LibXSLT": "statically links owned libexslt.a, libxslt.a and libxml2.a through explicit INC and LIBS",
        "Text-BibTeX": "links its bundled btparse library installed under the private Perl prefix",
    }.get(name)
    component = {
        "distribution": name,
        "version": record["version"],
        "source_root": source.name,
        "archive": str(retained.relative_to(prefix)),
        "archive_sha256": record["sha256"],
        "license_metadata": record["license"],
        "license_audit": "pending-source-license-audit",
        "retained_notices": notices,
        "build_system": build_system,
        "environment_support": environment_support,
        "native_linkage": native_linkage,
        "status": "building",
    }
    runner.record["components"].append(component)
    runner.save()
    if build_system == "Build.PL":
        configure = arch_command(arch, perl, "-I.", "Build.PL")
        build = arch_command(arch, perl, "Build")
        install = arch_command(arch, perl, "Build", "install")
    else:
        configure = arch_command(arch, perl, "-I.", "Makefile.PL", "INSTALLDIRS=site")
        if name == "XML-LibXSLT":
            configure = configure + ["INC=" + xsl_flags["cflags"], "LIBS=" + xsl_flags["libs"]]
        build = arch_command(arch, "/usr/bin/make", "-j" + str(jobs))
        install = arch_command(arch, "/usr/bin/make", "install")
    runner.run(name + ".configure", configure, source, environment, component=name)
    component["my_meta"] = check_metadata(source, lock, perl_information, work, environment, runner, arch)
    runner.save()
    runner.run(name + ".build", build, source, environment, component=name)
    runner.run(name + ".install", install, source, environment, component=name)
    component["status"] = "installed"
    runner.record["completed_distributions"] = index
    runner.save()


def build_biber(runner, arguments, lock, biber_archive, work, environment, perl, arch, prefix, perl_information):
    retained = retain_archive(prefix, biber_archive, arguments.biber_sha256)
    source = extract_distribution(retained, work / "extracted" / "biber")
    if source.name != "biblatex-biber-" + BIBER_VERSION:
        raise SourceError("Pinned Biber archive does not contain the expected biblatex-biber-" + BIBER_VERSION + " source root.")
    metadata = json.loads((source / "META.json").read_text(encoding="utf-8"))
    if str(metadata.get("version")) != BIBER_VERSION:
        raise SourceError("Pinned Biber source metadata does not identify version " + BIBER_VERSION + ".")
    if not (source / "Build.PL").is_file():
        raise SourceError("Pinned Biber source has no Build.PL.")
    notices = retain_notices(prefix, "biblatex-biber-" + BIBER_VERSION, source)
    component = {
        "component": "biber",
        "version": BIBER_VERSION,
        "source_root": source.name,
        "archive": str(retained.relative_to(prefix)),
        "archive_sha256": arguments.biber_sha256,
        "license_metadata": metadata.get("license", []),
        "license_note": "Retained META.json reports perl_5 while the retained README states the Artistic License 2.0; neither is treated as approval here.",
        "license_audit": "pending-source-license-audit",
        "retained_notices": notices,
        "build_system": "Build.PL",
        "status": "building",
    }
    runner.record["biber"]["source"] = component
    runner.save()
    runner.run("biber.configure", arch_command(arch, perl, "-I.", "Build.PL"), source, environment, component="biber")
    runner.record["biber"]["my_meta"] = check_metadata(source, lock, perl_information, work, environment, runner, arch)
    runner.save()
    runner.run("biber.build", arch_command(arch, perl, "Build"), source, environment, component="biber")
    runner.run("biber.install", arch_command(arch, perl, "Build", "install"), source, environment, component="biber")
    component["status"] = "installed"
    runner.save()


def verify_biber(prefix, perl_information, work, environment, runner, arch):
    sitelib = Path(perl_information["sitelib"])
    sitearch = Path(perl_information["sitearch"])
    biber = prefix / "bin/biber"
    if not biber.is_file() or not os.access(biber, os.X_OK):
        raise SourceError("Biber installation did not produce an executable bin/biber.")
    resolved = biber.resolve(strict=True)
    if not is_within(resolved, prefix):
        raise SourceError("Installed bin/biber resolves outside the private Perl prefix.")
    head = biber.read_bytes()[:1024]
    if not head.startswith(b"#!") or b"perl" not in head.split(b"\n", 1)[0].lower():
        raise SourceError("Installed bin/biber is not a textual Perl script.")
    if head.startswith(b"\xcf\xfa\xed\xfe") or head.startswith(b"\xca\xfe\xba\xbe"):
        raise SourceError("Installed bin/biber is a binary executable, not a Perl script.")
    required = (
        "Biber.pm",
        "Biber/Config.pm",
        "Biber/config.rnc",
        "Biber/config.rng",
        "Biber/bcf.rnc",
        "Biber/bcf.rng",
        "Biber/bcf.xsl",
        "Biber/biber-tool.conf",
        "Biber/LaTeX/recode_data.xml",
    )
    installed = {}
    for relative in required:
        candidates = [sitelib / relative, sitearch / relative]
        match = next((candidate for candidate in candidates if candidate.is_file() and candidate.stat().st_size > 0), None)
        if match is None:
            raise SourceError("Biber installation is missing required module or data: " + relative)
        installed[relative] = str(match)
    module = runner.capture_json(
        "biber-module-load",
        arch_command(arch, environment["PERL"], "-MJSON::PP", "-e", BIBER_MODULE_CODE),
        work,
        environment,
        "",
        component="biber",
    )
    if str(module.get("version")) != BIBER_VERSION:
        raise SourceError("Installed Biber::Config does not report version " + BIBER_VERSION + ".")
    if not is_within(module.get("module", ""), prefix):
        raise SourceError("Biber::Config was loaded from outside the private Perl prefix.")
    bundles = sorted(sitearch.rglob("*.bundle"))
    if not bundles:
        raise SourceError("Biber installation produced no XS bundles in the private archlib.")
    architectures = {}
    for bundle in bundles:
        if not is_within(bundle, prefix):
            raise SourceError("XS bundle resolves outside the private Perl prefix: " + str(bundle))
        output = runner.run(
            "bundle-arch-" + bundle.stem,
            ["/usr/bin/lipo", "-archs", str(bundle)],
            work,
            environment,
            capture=True,
            component="biber",
        )
        if arch not in output.split():
            raise SourceError("XS bundle does not contain the requested " + arch + " architecture: " + str(bundle))
        architectures[str(bundle.relative_to(sitearch))] = output
    return {
        "entry": str(biber),
        "module": module,
        "installed": installed,
        "xs_bundles": architectures,
        "btparse_library": str(prefix / "lib/libbtparse.dylib") if (prefix / "lib/libbtparse.dylib").is_file() else None,
        "interpreter_shebang": head.split(b"\n", 1)[0].decode("utf-8", "replace"),
        "startperl": perl_information["config"].get("startperl"),
    }


def copy_logs(source, destination):
    destination.mkdir(parents=True, exist_ok=True)
    for path in sorted(source.iterdir()):
        if path.is_file():
            shutil.copyfile(path, destination / path.name)


@contextmanager
def prefix_lock(prefix):
    prefix = existing_directory(prefix)
    path = prefix.parent / ("." + prefix.name + ".biber-build.lock")
    descriptor = os.open(path, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(descriptor, "r+") as handle:
        metadata = os.fstat(handle.fileno())
        if not stat.S_ISREG(metadata.st_mode) or metadata.st_nlink != 1:
            raise SourceError("The Biber build lock must be a private regular file.")
        try:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as error:
            raise SourceError("Another build is already using this Perl prefix.") from error
        yield


def build(arguments):
    if sys.platform != "darwin":
        raise SourceError("This recipe requires macOS and Apple's command-line developer tools.")
    lock_path = existing_file(arguments.lock)
    source_cache = existing_directory(arguments.source_cache)
    biber_archive = existing_file(arguments.biber_archive)
    perl_prefix = existing_directory(arguments.perl_prefix)
    native_prefix = existing_directory(arguments.native_prefix)
    pkg_config = existing_executable(arguments.pkg_config)
    work = fresh_path(arguments.work_dir)
    if overlapping(work, perl_prefix) or overlapping(work, native_prefix):
        raise SourceError("Work directory must not overlap the Perl or native install prefix.")
    if overlapping(perl_prefix, native_prefix):
        raise SourceError("Perl and native prefixes must be separate, non-overlapping directories.")

    lock, order = load_lock(lock_path, arguments.biber_sha256)
    verify_source(biber_archive, arguments.biber_sha256)
    archives = verify_distribution_archives(lock, order, source_cache)
    perl_record, perl = perl_build_record(perl_prefix, arguments.arch)
    metadata_files = native_static_preflight(native_prefix)

    work.mkdir(parents=True, exist_ok=False, mode=0o700)
    for name in ("home", "tmp", "extracted"):
        (work / name).mkdir(mode=0o700)
    build_tools = work / "build-tools"
    build_tools.mkdir(mode=0o700)
    proof_link = build_tools / "pkg-config"
    proof_link.symlink_to(pkg_config)
    if proof_link.resolve(strict=True) != pkg_config:
        raise SourceError("Private pkg-config symlink does not resolve to the supplied build tool.")

    provenance = perl_prefix / PROVENANCE
    provenance.mkdir(parents=True, exist_ok=True)
    for name in ("archives", "components"):
        (provenance / name).mkdir(parents=True, exist_ok=True)

    recipe = Path(__file__).resolve()
    shutil.copyfile(recipe, provenance / recipe.name)
    shutil.copyfile(recipe.with_name("runtime_sources.py"), provenance / "runtime_sources.py")
    shutil.copyfile(recipe.with_name("lock_biber_runtime.py"), provenance / "lock_biber_runtime.py")
    shutil.copyfile(perl_prefix / "build-record.json", provenance / "perl-build-record.json")
    shutil.copyfile(lock_path, provenance / "biber-source-lock.json")

    record = {
        "component": "biber-perl-runtime",
        "status": "preflight",
        "arch": arguments.arch,
        "deployment_target": DEPLOYMENT_TARGET,
        "runtime_approval": False,
        "distribution_approval": lock.get("distributionApproval"),
        "license_audit": "pending-source-license-audit",
        "lock": {
            "path": str(lock_path),
            "sha256": sha256_file(lock_path),
            "schemaVersion": lock["schemaVersion"],
            "biberVersion": lock["biberVersion"],
            "perlVersion": lock["perlVersion"],
            "distributionCount": len(order),
            "buildOrder": order,
        },
        "biber": {
            "version": BIBER_VERSION,
            "archive": str(biber_archive),
            "archive_sha256": arguments.biber_sha256,
        },
        "perl": {
            "interpreter": str(perl),
            "prefix": str(perl_prefix),
            "build_record": str(provenance / "perl-build-record.json"),
            "record": perl_record,
        },
        "native": {
            "prefix": str(native_prefix),
            "pkg_config_files": metadata_files,
        },
        "pkg_config": {
            "tool": str(pkg_config),
            "sha256": sha256_file(pkg_config),
            "private_symlink": str(proof_link),
            "host_architectures": host_tool_architectures(pkg_config),
            "policy": "build-only host-native tool; invoked without target-arch wrapping and never shipped with the product runtime; its own architecture is informational and need not match the target",
        },
        "environment_policy": {
            "inherited": "none; the build environment is constructed explicitly",
            "cleared": ["PERL5OPT", "PERL_MM_OPT", "PERL_MB_OPT", "PERL_CPANM_OPT", "host PERL5LIB", "CPAN client configuration", "DYLD_*", "LD_LIBRARY_PATH"],
            "path": ["private build tools", "owned Perl bin", "owned native bin", "system tools"],
            "perl5lib": "owned site lib and site arch directories only",
            "pkg_config": "owned native lib/pkgconfig only; empty PKG_CONFIG_PATH; the build-only pkg-config tool is invoked host-native without target-arch wrapping",
            "alien": "ALIEN_INSTALL_TYPE=system, ALIEN_INSTALL_NETWORK=0 and ALIEN_BUILD_PKG_CONFIG=PkgConfig::CommandLine are confirmed against the locked Alien::Build sources; the unsupported ALIEN_BUILD_NETWORK name is not used",
            "native_config": "XML2_CONFIG and XSLT_CONFIG select owned native config scripts; XML-LibXSLT also receives explicit INC and LIBS from owned pkg-config metadata",
        },
        "native_dependency_inspection": {
            "status": "deferred",
            "owner": "lead",
            "method": "inspect installed XS bundles with otool -L outside this build",
            "executed": False,
        },
        "comments": "Distribution license metadata is retained but not approved here; unknown or aggregate licenses require the lead's source-license audit.",
        "components": [],
        "commands": [],
    }
    locations = [
        (native_prefix, "${NATIVE_PREFIX}"),
        (perl_prefix, "${PERL_PREFIX}"),
        (work, "${WORK}"),
    ]
    runner = BuildLog(perl_prefix, work, record, locations)
    try:
        minimal_environment = {
            "PATH": SYSTEM_PATH,
            "HOME": str(work / "home"),
            "TMPDIR": str(work / "tmp"),
            "LC_ALL": "C",
            "LANG": "C",
        }
        sdk = Path(runner.run("sdk", arch_command(arguments.arch, "/usr/bin/xcrun", "--sdk", "macosx", "--show-sdk-path"), work, minimal_environment, capture=True)).resolve(strict=True)
        if not sdk.is_dir():
            raise SourceError("xcrun did not identify a macOS SDK directory.")
        locations.insert(0, (sdk, "${SDKROOT}"))
        record["sdk_root"] = str(sdk)
        compiler = runner.run("compiler-path", arch_command(arguments.arch, "/usr/bin/xcrun", "--sdk", "macosx", "--find", "clang"), work, minimal_environment, capture=True)
        compiler_identity = runner.run("compiler-identity", arch_command(arguments.arch, "/usr/bin/clang", "--version"), work, minimal_environment, capture=True)
        record["compiler"] = {"driver": "/usr/bin/clang", "selected_path": compiler, "identity": compiler_identity}
        pkg_version = runner.run("pkg-config-version", [str(proof_link), "--version"], work, minimal_environment, capture=True)
        record["pkg_config"]["version"] = pkg_version
        minimal_environment["SDKROOT"] = str(sdk)
        perl_information = perl_runtime_preflight(perl, perl_record, work, minimal_environment, runner, arguments.arch, perl_prefix)
        if normalized_perl_version(lock["perlVersion"]) != normalized_perl_version(perl_information["version"]):
            raise SourceError("The frozen lock Perl version does not match the owned interpreter.")
        record["perl"].update({
            "version": perl_information["version"],
            "config": perl_information["config"],
            "site_lib": perl_information["sitelib"],
            "site_arch": perl_information["sitearch"],
            "core_module_count": len(perl_information["core"]),
        })
        environment = {
            "PATH": str(build_tools) + ":" + str(perl_prefix / "bin") + ":" + str(native_prefix / "bin") + ":" + SYSTEM_PATH,
            "HOME": str(work / "home"),
            "TMPDIR": str(work / "tmp"),
            "LC_ALL": "C",
            "LANG": "C",
            "CONFIG_SITE": "/dev/null",
            "MACOSX_DEPLOYMENT_TARGET": DEPLOYMENT_TARGET,
            "SDKROOT": str(sdk),
            "PERL5LIB": perl_information["sitelib"] + ":" + perl_information["sitearch"],
            "PERL": str(perl),
            "PERL_MM_USE_DEFAULT": "1",
            "ARCHFLAGS": "-arch " + arguments.arch,
            "OPENSSL_PREFIX": str(native_prefix),
            "XML2_CONFIG": str(native_prefix / "bin/xml2-config"),
            "XSLT_CONFIG": str(native_prefix / "bin/xslt-config"),
            "ALIEN_INSTALL_TYPE": "system",
            "ALIEN_INSTALL_NETWORK": "0",
            "ALIEN_BUILD_PKG_CONFIG": "PkgConfig::CommandLine",
            "PKG_CONFIG": str(proof_link),
            "PKG_CONFIG_LIBDIR": str(native_prefix / "lib/pkgconfig"),
            "PKG_CONFIG_PATH": "",
            "PKG_CONFIG_SYSROOT_DIR": "",
        }
        record["environment"] = environment
        inc = runner.run("perl-module-search-path", arch_command(arguments.arch, perl, "-e", PERL_INC_CODE), work, environment, capture=True).splitlines()
        if not inc:
            raise SourceError("The owned Perl reported an empty module search path.")
        for entry in inc:
            if entry in ("", "."):
                raise SourceError("The build Perl module search path contains a relative entry.")
            if not is_within(entry, perl_prefix):
                raise SourceError("The build Perl module search path contains a non-private entry: " + entry)
        native_information = native_runtime_preflight(native_prefix, work, environment, runner, arguments.arch, sdk)
        record["native"].update(native_information)
        xsl_flags = native_information["xslt_build_flags"]
        record["status"] = "building"
        runner.save()
        for index, name in enumerate(order, start=1):
            build_component(runner, index, name, lock, archives[name], work, environment, perl, arguments.arch, arguments.jobs, perl_prefix, xsl_flags, perl_information)
        build_biber(runner, arguments, lock, biber_archive, work, environment, perl, arguments.arch, perl_prefix, perl_information)
        verified = verify_biber(perl_prefix, perl_information, work, environment, runner, arguments.arch)
        record["biber"]["installed"] = verified
        record["status"] = "complete"
    except BaseException as error:
        record["status"] = "failed"
        record["error"] = str(error)
        raise
    finally:
        runner.save()
        try:
            copy_logs(work / "logs", perl_prefix / PROVENANCE / "logs")
        except OSError as error:
            sys.stderr.write("Unable to retain build logs in the Perl prefix: " + str(error) + "\n")
    print("Built raw Biber " + BIBER_VERSION + " Perl runtime for " + arguments.arch + " at " + str(perl_prefix), flush=True)


def main():
    parser = argparse.ArgumentParser(description="Build the locked Biber 2.22 Perl runtime from frozen, SHA-pinned sources into an existing private Perl prefix.")
    parser.add_argument("--lock", required=True, type=Path)
    parser.add_argument("--source-cache", required=True, type=Path)
    parser.add_argument("--biber-archive", required=True, type=Path)
    parser.add_argument("--biber-sha256", required=True)
    parser.add_argument("--perl-prefix", required=True, type=Path)
    parser.add_argument("--native-prefix", required=True, type=Path)
    parser.add_argument("--pkg-config", required=True, type=Path)
    parser.add_argument("--work-dir", required=True, type=Path)
    parser.add_argument("--arch", required=True, choices=("arm64", "x86_64"))
    parser.add_argument("--jobs", type=positive_integer, default=2)
    arguments = parser.parse_args()
    previous_umask = os.umask(0o077)
    try:
        with prefix_lock(arguments.perl_prefix):
            build(arguments)
    except subprocess.CalledProcessError as error:
        detail = "exit status " + str(error.returncode)
        if error.stderr:
            detail += ": " + str(error.stderr).strip()[:4096]
        parser.exit(1, "Biber Perl runtime build failed with " + detail + " (command " + json.dumps(error.cmd)[:2048] + ")\n")
    except (SourceError, LockError, OSError, ValueError, tarfile.TarError, subprocess.SubprocessError) as error:
        parser.exit(1, "Biber Perl runtime build failed: " + str(error) + "\n")
    finally:
        os.umask(previous_umask)


if __name__ == "__main__":
    main()
