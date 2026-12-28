#!/usr/bin/env python3
"""Compare two published crates.io packages and their direct dependencies."""

from __future__ import annotations

import argparse
import difflib
import hashlib
import io
import json
import os
import re
import sys
import tarfile
import urllib.error
import urllib.parse
import urllib.request
from typing import NamedTuple

INDEX_URL = "https://index.crates.io"
DOWNLOAD_URL = "https://static.crates.io/crates"
MAX_PACKAGE_BYTES = 128 * 1024 * 1024
CRATE_NAME = re.compile(r"[A-Za-z][A-Za-z0-9_-]{0,63}")
VERSION = re.compile(
    r"[0-9]+\.[0-9]+\.[0-9]+(?:-[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*)?"
    r"(?:\+[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*)?"
)
CONTROL_CHAR = re.compile(r"[\x00-\x08\x0b-\x1f\x7f-\x9f\u202a-\u202e\u2066-\u2069\ud800-\udfff]")


class PackageFile(NamedTuple):
    mode: int
    contents: bytes


def download(url: str) -> bytes:
    request = urllib.request.Request(url, headers={"User-Agent": "akku-cargo-diff/1"})
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            data = response.read(MAX_PACKAGE_BYTES + 1)
    except urllib.error.HTTPError as error:
        raise ValueError(f"{url} returned HTTP {error.code}") from error
    except urllib.error.URLError as error:
        raise ValueError(f"{url}: {error.reason}") from error

    if len(data) > MAX_PACKAGE_BYTES:
        raise ValueError(f"{url} exceeds the download size limit")
    return data


def registry_versions(crate: str, versions: set[str]) -> dict[str, dict]:
    # Cargo's sparse index files contain one JSON line per published release.
    name = crate.lower()
    prefixes = {1: "1", 2: "2", 3: f"3/{name[0]}"}
    prefix = prefixes.get(len(name), f"{name[:2]}/{name[2:4]}")
    data = download(f"{INDEX_URL}/{prefix}/{name}")
    entries = {}
    for line in data.splitlines():
        entry = json.loads(line)
        if entry["vers"] in versions:
            entries[entry["vers"]] = entry
    missing_versions = versions - entries.keys()
    if missing_versions:
        missing = ", ".join(sorted(missing_versions))
        raise ValueError(f"{crate} versions missing from the crates.io index: {missing}")
    return entries


def load_package(entry: dict) -> dict[str, PackageFile]:
    name = entry["name"]
    version = entry["vers"]
    root = f"{name}-{version}"
    url = f"{DOWNLOAD_URL}/{urllib.parse.quote(name)}/{urllib.parse.quote(root)}.crate"
    data = download(url)
    checksum = hashlib.sha256(data).hexdigest()
    if checksum != entry["cksum"]:
        raise ValueError(f"SHA-256 mismatch for {root}: got {checksum}")

    # Read regular members in memory without extracting anything to disk.
    files = {}
    total_size = 0
    with tarfile.open(fileobj=io.BytesIO(data), mode="r|gz") as archive:
        for member in archive:
            if member.isdir():
                continue
            prefix, _, path = member.name.partition("/")
            if (
                prefix != root
                or any(part in {"", ".", ".."} for part in path.split("/"))
                or not member.isfile()
                or path in files
            ):
                raise ValueError(f"{root} contains an unexpected member {member.name!r}")
            total_size += member.size
            if total_size > MAX_PACKAGE_BYTES:
                raise ValueError(f"{root} exceeds the unpacked size limit")
            with archive.extractfile(member) as contents:
                files[path] = PackageFile(member.mode & 0o7777, contents.read())

    return files


def dependency_declarations(entry: dict) -> dict[str, str]:
    sections = {
        "normal": "dependencies",
        "dev": "dev-dependencies",
        "build": "build-dependencies",
    }
    declarations = {}
    for dependency in entry["deps"]:
        kind = dependency.get("kind") or "normal"
        section = sections.get(kind, f"{kind}-dependencies")
        target = dependency.get("target")
        if target is not None:
            section = f"target.{json.dumps(target)}.{section}"
        name = f"[{section}] {dependency['name']}"
        options = {
            key: value
            for key, value in dependency.items()
            if key not in {"name", "target", "kind"} and value is not None
        }
        if "features" in options:
            options["features"] = sorted(options["features"])
        declarations[name] = json.dumps(options, sort_keys=True)
    return declarations


def print_dependency_diff(old_entry: dict, new_entry: dict) -> None:
    print("\nDeclared direct dependencies (crates.io index)")
    old = dependency_declarations(old_entry)
    new = dependency_declarations(new_entry)
    if old == new:
        print("  No changes.")
        return

    for name in sorted(old.keys() | new.keys()):
        if old.get(name) == new.get(name):
            continue
        if name in old:
            print(f"- {name} {old[name]}")
        if name in new:
            print(f"+ {name} {new[name]}")


def text_lines(data: bytes) -> list[str] | None:
    if b"\x00" in data:
        return None
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError:
        return None
    return io.StringIO(text, newline="\n").readlines()


def show_control_chars(text: str) -> str:
    return CONTROL_CHAR.sub(lambda match: ascii(match[0])[1:-1], text)


def binary_description(file: PackageFile | None) -> str:
    if file is None:
        return "absent"
    digest = hashlib.sha256(file.contents).hexdigest()
    return f"{len(file.contents)} bytes, SHA-256 {digest}"


def print_file_diff(
    path: str,
    old: PackageFile | None,
    new: PackageFile | None,
    old_version: str,
    new_version: str,
) -> None:
    visible_path = show_control_chars(path).replace("\n", r"\n").replace("\t", r"\t")
    print(f"\n{visible_path}")
    if old is None:
        print(f"  Added (mode {new.mode:04o})")
    elif new is None:
        print(f"  Removed (mode {old.mode:04o})")
    elif old.mode != new.mode:
        print(f"  Mode {old.mode:04o} -> {new.mode:04o}")

    if old is not None and new is not None and old.contents == new.contents:
        return

    old_lines = text_lines(old.contents) if old is not None else []
    new_lines = text_lines(new.contents) if new is not None else []
    if old_lines is None or new_lines is None:
        print(f"  Binary change: {binary_description(old)} -> {binary_description(new)}")
        return

    patch = difflib.unified_diff(
        old_lines,
        new_lines,
        fromfile=f"{old_version}/{visible_path}" if old is not None else "/dev/null",
        tofile=f"{new_version}/{visible_path}" if new is not None else "/dev/null",
    )
    for line in patch:
        # Keep CRLF line endings visible while escaping terminal control characters.
        print(show_control_chars(line), end="")
        if not line.endswith("\n"):
            print("\n\\ No newline at end of file")


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Show a file diff and direct dependency changes between two published crates.io versions.",
        epilog="The file diff includes Cargo.lock when shipped. Cargo dependency resolution is not run.",
    )
    parser.add_argument("crate", help="crates.io package name")
    parser.add_argument("old_version", help="old exact version")
    parser.add_argument("new_version", help="new exact version")
    args = parser.parse_args()
    if not CRATE_NAME.fullmatch(args.crate):
        parser.error(f"invalid crate name {args.crate!r}")
    for version in (args.old_version, args.new_version):
        if not VERSION.fullmatch(version):
            parser.error(f"invalid version {version!r}")

    try:
        entries = registry_versions(args.crate, {args.old_version, args.new_version})
        old_entry = entries[args.old_version]
        new_entry = entries[args.new_version]
        old_files = load_package(old_entry)
        new_files = old_files if old_entry is new_entry else load_package(new_entry)
    except (ValueError, KeyError, OSError, EOFError, tarfile.TarError) as error:
        print(f"cargo-diff: {error}", file=sys.stderr)
        return 1

    for entry in (old_entry, new_entry):
        yanked = " (yanked)" if entry.get("yanked") else ""
        print(f"{entry['name']} {entry['vers']}{yanked}  SHA-256 {entry['cksum']}")
    print_dependency_diff(old_entry, new_entry)

    changed = [
        path
        for path in sorted(old_files.keys() | new_files.keys())
        if old_files.get(path) != new_files.get(path)
    ]
    print(f"\nPublished crate files changed: {len(changed)}")
    for path in changed:
        print_file_diff(
            path,
            old_files.get(path),
            new_files.get(path),
            args.old_version,
            args.new_version,
        )
    return 0


if __name__ == "__main__":
    try:
        exit_code = main()
        sys.stdout.flush()
    except BrokenPipeError:
        # Keep interpreter shutdown from flushing the broken stream again.
        with open(os.devnull, "wb") as sink:
            os.dup2(sink.fileno(), sys.stdout.fileno())
        exit_code = 1
    sys.exit(exit_code)
