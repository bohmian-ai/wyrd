#!/usr/bin/env python3
"""Wyrd pre-push hook. Verify the outgoing Cargo sources without using Cargo's cache."""

import os
import posixpath
import re
import subprocess
import sys
import tempfile
import tomllib
from pathlib import PurePosixPath
from urllib.parse import urlsplit

Pin = tuple[str, str]


def git(*args: str) -> str:
    return subprocess.check_output(["git", *args], text=True, stdin=subprocess.DEVNULL)


def pin(url: str, revision: str, location: str) -> Pin:
    parsed = urlsplit(url)
    if parsed.scheme not in {"https", "ssh", "git"} or not parsed.hostname:
        raise ValueError(
            f"{location}: local Git source. Push the fork and use its remote URL."
        )
    if not re.fullmatch("[0-9a-f]{40}", revision):
        raise ValueError(
            f"{location}: pin {parsed.path} to a full commit SHA with rev."
        )
    return url, revision


def sources(tree: str) -> set[Pin]:
    files = set(git("ls-tree", "-rz", "--name-only", tree).split("\0"))
    pins = set()
    for name in sorted(files):
        path = PurePosixPath(name)
        config = path.parent.name == ".cargo" and path.name in {"config", "config.toml"}
        if not config and path.name not in {"Cargo.toml", "Cargo.lock"}:
            continue
        data = tomllib.loads(git("show", f"{tree}:{name}"))
        location = f"{tree[:10]}:{name}"
        if path.name == "Cargo.lock":
            for package in data.get("package", []):
                source = package.get("source", "")
                if source.startswith("git+"):
                    url, _, sha = source[4:].partition("#")
                    pins.add(
                        pin(
                            url.partition("?")[0],
                            sha,
                            f"{location} ({package['name']})",
                        )
                    )
            continue

        tables = [*data.get("patch", {}).values(), data.get("replace", {})]
        if config:
            if data.get("paths"):
                raise ValueError(f"{location}: remove local Cargo path overrides.")
            for source in data.get("source", {}).values():
                if "local-registry" in source or "directory" in source:
                    raise ValueError(f"{location}: local Cargo source override.")
            tables.append(data.get("source", {}))
        else:
            for scope in (
                data,
                data.get("workspace", {}),
                *data.get("target", {}).values(),
            ):
                for section in (
                    "dependencies",
                    "dev-dependencies",
                    "build-dependencies",
                ):
                    tables.append(scope.get(section, {}))
        for table in tables:
            for crate, spec in table.items():
                if not isinstance(spec, dict):
                    continue
                if "git" in spec:
                    pins.add(
                        pin(spec["git"], spec.get("rev", ""), f"{location} ({crate})")
                    )
                if "path" in spec:
                    manifest = posixpath.normpath(
                        str(path.parent / spec["path"] / "Cargo.toml")
                    )
                    if manifest not in files:
                        raise ValueError(
                            f"{location}: {crate} path missing from the committed tree: {spec['path']}"
                        )
    return pins


def verify_remote(url: str, sha: str) -> None:
    # A branch can advance beyond a valid pin. Fetch just the commit into
    # an empty store so neither a cached object nor a branch name suffices.
    with tempfile.TemporaryDirectory() as repo:
        subprocess.run(["git", "init", "--bare", "-q", repo], check=True)
        fetch = subprocess.run(
            [
                "git",
                "-C",
                repo,
                "fetch",
                "--quiet",
                "--no-tags",
                "--depth=1",
                "--filter=tree:0",
                url,
                sha,
            ],
            stdin=subprocess.DEVNULL,
            check=False,
            timeout=45,
        )
        if fetch.returncode:
            raise ValueError(
                f"Cannot fetch {sha} from {urlsplit(url).path}. Check access and push the fork first."
            )


def main() -> None:
    tips = set()
    for line in sys.stdin:
        _, oid, _, _ = line.split()
        if oid.strip("0"):  # Ref deletions have no outgoing tree.
            tips.add(oid)
    pins = set()
    for tip in sorted(tips):
        pins.update(sources(tip))
    if pins:
        for key in git("rev-parse", "--local-env-vars").splitlines():
            os.unsetenv(key)
        os.putenv("GIT_TERMINAL_PROMPT", "0")
        os.putenv("GIT_ALLOW_PROTOCOL", "https:ssh:git")
        for url, sha in sorted(pins):
            verify_remote(url, sha)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        sys.exit(f"Push blocked by Wyrd fork check: {error}")
