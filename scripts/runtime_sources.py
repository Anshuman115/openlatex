import argparse
import hashlib
import os
import posixpath
import shutil
import tarfile
from pathlib import Path, PurePosixPath


class SourceError(Exception):
    pass


def verify_source(archive, expected_sha256):
    if len(expected_sha256) != 64 or any(character not in "0123456789abcdef" for character in expected_sha256):
        raise SourceError("A lowercase SHA-256 source digest is required.")
    digest = hashlib.sha256()
    with Path(archive).open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(block)
    if digest.hexdigest() != expected_sha256:
        raise SourceError("Source archive does not match its pinned SHA-256 digest.")


def contained_name(name):
    path = PurePosixPath(name)
    if path.is_absolute() or ".." in path.parts or "\x00" in name:
        raise SourceError("Source archive path escapes its extraction root: " + name)
    normalized = posixpath.normpath(name)
    if normalized in ("", "."):
        return None
    return normalized


def contained_link(name, target, hardlink=False):
    if PurePosixPath(target).is_absolute() or "\x00" in target:
        raise SourceError("Source archive link escapes its extraction root: " + name)
    resolved = posixpath.normpath(target if hardlink else posixpath.join(posixpath.dirname(name), target))
    if resolved == ".." or resolved.startswith("../") or resolved.startswith("/"):
        raise SourceError("Source archive link escapes its extraction root: " + name)
    return resolved


def extract_source(archive, destination):
    destination = Path(destination)
    if destination.exists() or destination.is_symlink():
        raise SourceError("Source extraction destination already exists: " + str(destination))
    with tarfile.open(archive, "r:*") as source:
        members = source.getmembers()
        if len(members) > 200000:
            raise SourceError("Source archive has too many entries.")
        names = {}
        links = {}
        size = 0
        for member in members:
            name = contained_name(member.name)
            if name is None:
                if not member.isdir():
                    raise SourceError("Source archive root entry must be a directory.")
                continue
            if name in names:
                raise SourceError("Source archive repeats a destination: " + name)
            if not (member.isfile() or member.isdir() or member.issym() or member.islnk()):
                raise SourceError("Source archive contains an unsupported entry: " + name)
            size += member.size
            if size > 4 * 1024 * 1024 * 1024:
                raise SourceError("Expanded source archive exceeds the extraction limit.")
            names[name] = member
            if member.issym() or member.islnk():
                links[name] = contained_link(name, member.linkname, member.islnk())
        for name in names:
            for parent in PurePosixPath(name).parents:
                if str(parent) in links:
                    raise SourceError("Source archive writes through a link: " + name)
        for name, target in links.items():
            member = names[name]
            if member.islnk() and (target not in names or not names[target].isfile()):
                raise SourceError("Source archive hard link does not identify a regular source file: " + name)
        destination.mkdir(parents=False, exist_ok=False)
        try:
            for name, member in names.items():
                path = destination / name
                if member.isdir():
                    path.mkdir(parents=True, exist_ok=True)
                elif member.isfile():
                    path.parent.mkdir(parents=True, exist_ok=True)
                    content = source.extractfile(member)
                    if content is None:
                        raise SourceError("Source archive file has no readable content: " + name)
                    with content, path.open("xb") as output:
                        shutil.copyfileobj(content, output, 1024 * 1024)
                    path.chmod(member.mode & 0o777)
            for name, target in links.items():
                member = names[name]
                path = destination / name
                path.parent.mkdir(parents=True, exist_ok=True)
                if member.islnk():
                    os.link(destination / target, path, follow_symlinks=False)
                else:
                    path.symlink_to(member.linkname)
            extraction_root = destination.resolve(strict=True)
            for name in links:
                try:
                    resolved = (destination / name).resolve()
                except (OSError, RuntimeError) as error:
                    raise SourceError("Source archive contains a cyclic or invalid link: " + name) from error
                if resolved != extraction_root and extraction_root not in resolved.parents:
                    raise SourceError("Source archive link chain escapes its extraction root: " + name)
            for name, member in sorted(names.items(), key=lambda item: len(PurePosixPath(item[0]).parts), reverse=True):
                if member.isdir():
                    (destination / name).chmod(member.mode & 0o777)
        except BaseException:
            for root, directories, _files in os.walk(destination):
                Path(root).chmod(0o700)
                for directory in directories:
                    path = Path(root) / directory
                    if not path.is_symlink():
                        path.chmod(0o700)
            shutil.rmtree(destination)
            raise
    return destination


def main():
    parser = argparse.ArgumentParser(description="Verify and extract a pinned runtime source archive.")
    parser.add_argument("--archive", required=True, type=Path)
    parser.add_argument("--sha256", required=True)
    parser.add_argument("--destination", required=True, type=Path)
    arguments = parser.parse_args()
    try:
        verify_source(arguments.archive, arguments.sha256)
        extract_source(arguments.archive, arguments.destination)
    except (SourceError, OSError, tarfile.TarError) as error:
        parser.exit(1, "Source preparation failed: " + str(error) + "\n")
    print("Verified source extracted at " + str(arguments.destination.resolve()))


if __name__ == "__main__":
    main()
