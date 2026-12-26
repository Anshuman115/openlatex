import argparse
import concurrent.futures
import hashlib
import json
import os
import re
import subprocess
import tarfile
import urllib.parse
import urllib.request
from pathlib import Path

from runtime_sources import SourceError, verify_source


class LockError(Exception):
    pass


def distribution_order(records):
    result = []
    pending = set(records)
    while pending:
        ready = []
        for name in sorted(pending):
            dependencies = set(records[name]["dependencies"])
            if dependencies - set(records):
                raise LockError("Dependency closure is incomplete for " + name)
            if not dependencies.intersection(pending):
                ready.append(name)
        if not ready:
            raise LockError("Runtime dependency cycle: " + ", ".join(sorted(pending)))
        result.extend(ready)
        pending.difference_update(ready)
    return result


def perl_json(perl, code, value=None):
    environment = {"PATH": "/usr/bin:/bin", "LC_ALL": "C", "LANG": "C"}
    process = subprocess.run([str(perl), "-MJSON::PP", "-MCPAN::Meta::Requirements", "-MModule::CoreList", "-e", code], input=json.dumps(value) if value is not None else "", text=True, capture_output=True, env=environment, check=True, timeout=30)
    return json.loads(process.stdout)


def get_metadata(kind, name, cache):
    if re.fullmatch(r"[A-Za-z0-9_:.-]+", name) is None:
        raise LockError("Unsafe CPAN metadata identifier: " + name)
    destination = cache / (kind + "-" + name.replace("::", "__") + ".json")
    if destination.exists():
        return json.loads(destination.read_text())
    url = "https://fastapi.metacpan.org/v1/" + kind + "/" + urllib.parse.quote(name, safe="")
    with urllib.request.urlopen(url, timeout=45) as response:
        data = response.read(8 * 1024 * 1024 + 1)
    if len(data) > 8 * 1024 * 1024:
        raise LockError("CPAN metadata exceeds the size limit: " + name)
    parsed = json.loads(data)
    destination.write_bytes(data)
    return parsed


def runtime_dependencies(record):
    return [dependency for dependency in record.get("dependency", []) if dependency.get("relationship") == "requires" and dependency.get("phase") in {"configure", "build", "runtime"}]


def module_version(record, name):
    for module in record.get("module", []):
        if module.get("name") == name:
            return str(module.get("version", "0"))
    return str(record.get("version", "0"))


def resolve(arguments):
    verify_source(arguments.biber_archive, arguments.biber_sha256)
    with tarfile.open(arguments.biber_archive) as archive:
        data = archive.extractfile("biblatex-biber-2.22/META.json")
        if data is None:
            raise LockError("The pinned Biber source does not contain META.json.")
        biber = json.load(data)
    if biber.get("version") != "2.22":
        raise LockError("Only the audited Biber 2.22 source is accepted by this recipe.")
    perl = arguments.perl.resolve(strict=True)
    core = perl_json(perl, 'my $v=$Module::CoreList::version{$]}; die "No target core inventory" unless $v; print encode_json({version=>"$^V",modules=>{map { $_ => defined($v->{$_}) ? "$v->{$_}" : "0" } keys %$v}});')
    cache = arguments.cache_dir.resolve()
    cache.mkdir(parents=True, exist_ok=True)
    dynamic = {}
    if arguments.dynamic_prerequisites:
        dynamic = json.loads(arguments.dynamic_prerequisites.read_text())
        if not isinstance(dynamic, dict):
            raise LockError("Dynamic prerequisites must map distribution names to requirement lists.")
        for distribution, dependencies in dynamic.items():
            if re.fullmatch(r"[A-Za-z0-9_-]+", distribution) is None or not isinstance(dependencies, list):
                raise LockError("Invalid dynamic prerequisite distribution.")
            for dependency in dependencies:
                if not isinstance(dependency, dict) or dependency.get("relationship") != "requires" or dependency.get("phase") not in {"configure", "build", "runtime"}:
                    raise LockError("Dynamic prerequisites must declare required configure/build/runtime modules.")
                if not isinstance(dependency.get("module"), str) or re.fullmatch(r"[A-Za-z_][A-Za-z0-9_:]*", dependency["module"]) is None or not isinstance(dependency.get("version"), str):
                    raise LockError("Invalid dynamic module/version requirement.")
    requirements = {}
    for phase in ("configure", "build", "runtime"):
        for module, version in biber["prereqs"].get(phase, {}).get("requires", {}).items():
            requirements.setdefault(module, set()).add(str(version))
    satisfied_cache = {}

    def satisfies(have, required):
        key = (have, required)
        if key not in satisfied_cache:
            satisfied_cache[key] = perl_json(perl, 'my $v=decode_json(do {local $/;<STDIN>}); my $r=CPAN::Meta::Requirements->new; $r->add_string_requirement("target",$v->[1]); print encode_json($r->accepts_module("target",$v->[0]) ? JSON::PP::true : JSON::PP::false);', [have, required])
        return satisfied_cache[key]

    records = {}
    modules = {}
    core_used = {}
    checked = {}
    while True:
        unresolved = []
        for module, versions in sorted(requirements.items()):
            marker = tuple(sorted(versions))
            if checked.get(module) == marker:
                continue
            if module == "perl":
                available = core["version"]
            else:
                available = core["modules"].get(module)
            if available is not None and all(satisfies(available, version) for version in versions):
                core_used[module] = {"version": available, "requirements": sorted(versions)}
                checked[module] = marker
            else:
                unresolved.append(module)
        if not unresolved:
            break
        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
            fetched = dict(zip(unresolved, pool.map(lambda name: get_metadata("module", name, cache), unresolved)))
        distributions = set()
        for module, record in fetched.items():
            if record.get("authorized") is not True or record.get("status") != "latest" or record.get("maturity") != "released":
                raise LockError("CPAN module is not an authorized stable indexed release: " + module)
            available = module_version(record, module)
            if not all(satisfies(available, required) for required in requirements[module]):
                raise LockError("Indexed module version cannot satisfy the runtime requirement: " + module)
            distribution = record["distribution"]
            modules[module] = {"distribution": distribution, "version": available, "release": record["release"]}
            checked[module] = tuple(sorted(requirements[module]))
            distributions.add(distribution)
        missing = sorted(distributions - set(records))
        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
            releases = list(pool.map(lambda name: get_metadata("release", name, cache), missing))
        for release in releases:
            if release.get("authorized") is not True or release.get("maturity") != "released":
                raise LockError("CPAN distribution is not an authorized stable release: " + release.get("distribution", "unknown"))
            digest = release.get("checksum_sha256", "")
            url = release.get("download_url", "")
            if re.fullmatch(r"[0-9a-f]{64}", digest) is None or not url.startswith("https://"):
                raise LockError("A distribution lacks authenticated-source metadata: " + release["distribution"])
            dependencies = runtime_dependencies(release) + dynamic.get(release["distribution"], [])
            records[release["distribution"]] = {
                "distribution": release["distribution"], "version": str(release["version"]),
                "author": release["author"], "archive": release["archive"],
                "url": url, "sha256": digest, "license": release.get("license", []),
                "source_metadata": "release-" + release["distribution"] + ".json",
                "module_requirements": dependencies,
                "dynamic_config": release.get("metadata", {}).get("dynamic_config", False),
            }
            for dependency in dependencies:
                requirements.setdefault(dependency["module"], set()).add(str(dependency["version"]))
        print("Resolved {} distributions; {} module requirements".format(len(records), len(requirements)), flush=True)
    for record in records.values():
        dependencies = set()
        for dependency in record["module_requirements"]:
            module = dependency["module"]
            available = core["version"] if module == "perl" else core["modules"].get(module)
            if available is not None and satisfies(available, str(dependency["version"])):
                continue
            if module not in modules:
                raise LockError("A source dependency was not resolved: " + module)
            provider = modules[module]["distribution"]
            if provider != record["distribution"]:
                dependencies.add(provider)
        record["dependencies"] = sorted(dependencies)
    order = distribution_order(records)
    lock = {
        "schemaVersion": 1, "biberVersion": "2.22", "biberSourceSha256": arguments.biber_sha256,
        "perlVersion": core["version"], "coreModulesUsed": core_used, "modules": modules,
        "distributions": records, "buildOrder": order,
        "distributionApproval": "pending-source-license-and-native-dependency-audit",
        "dynamicPrerequisites": dynamic,
    }
    arguments.output.parent.mkdir(parents=True, exist_ok=True)
    with arguments.output.open("x") as output:
        json.dump(lock, output, indent=2, sort_keys=True)
        output.write("\n")
    if arguments.source_cache:
        arguments.source_cache.mkdir(parents=True, exist_ok=True)
        for name in order:
            record = records[name]
            destination = arguments.source_cache / record["archive"]
            if Path(record["archive"]).name != record["archive"]:
                raise LockError("Unsafe source archive name: " + record["archive"])
            if destination.exists():
                verify_source(destination, record["sha256"])
                continue
            temporary = destination.with_name(destination.name + ".part")
            try:
                with urllib.request.urlopen(record["url"], timeout=90) as source, temporary.open("xb") as output:
                    size = 0
                    while True:
                        block = source.read(1024 * 1024)
                        if not block:
                            break
                        size += len(block)
                        if size > 256 * 1024 * 1024:
                            raise LockError("Dependency archive exceeds the download limit: " + name)
                        output.write(block)
                verify_source(temporary, record["sha256"])
                os.link(temporary, destination)
            finally:
                temporary.unlink(missing_ok=True)
    print("Locked {} exact source distributions at {}".format(len(records), arguments.output))


def main():
    parser = argparse.ArgumentParser(description="Freeze the exact source dependency closure for Biber 2.22.")
    parser.add_argument("--perl", type=Path, required=True)
    parser.add_argument("--biber-archive", type=Path, required=True)
    parser.add_argument("--biber-sha256", required=True)
    parser.add_argument("--cache-dir", type=Path, required=True)
    parser.add_argument("--source-cache", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--dynamic-prerequisites", type=Path)
    arguments = parser.parse_args()
    try:
        resolve(arguments)
    except (LockError, SourceError, OSError, ValueError, subprocess.SubprocessError, tarfile.TarError) as error:
        parser.exit(1, "Runtime dependency locking failed: " + str(error) + "\n")


if __name__ == "__main__":
    main()
