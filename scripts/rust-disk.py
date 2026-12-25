#!/usr/bin/env python3
"""Inspect Cargo target disk usage and perform safe explicit cleanup."""

from __future__ import annotations

import argparse
import os
import re
import shutil
import stat
import subprocess
from collections import defaultdict
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
TEMP_CHECK_NAMES = ("napi-check", "benchmark-sdk")
TEMP_CHECK_PREFIXES = ("napi-check.",)
FAST_CACHE_NAMES = ("release-fast", "profiling", "benchmark-sdk")
# Cargo's hashed, extensionless executable names in deps/.
HASHED_EXECUTABLE = re.compile(r"[^.]+-[0-9a-f]{16}")


def _target_root() -> Path:
    raw = os.environ.get("CARGO_TARGET_DIR")
    if raw:
        path = Path(raw)
        return path if path.is_absolute() else REPO_ROOT / path
    return REPO_ROOT / "target"


def _detect_host_triple() -> str | None:
    """Detect the active host target triple from `rustc -vV` (overrideable for tests)."""
    override = os.environ.get("WYRD_RUST_DISK_HOST_TRIPLE")
    if override:
        return override.strip() or None
    try:
        out = subprocess.check_output(["rustc", "-vV"], text=True, stderr=subprocess.DEVNULL)
    except (OSError, subprocess.CalledProcessError):
        return None
    for line in out.splitlines():
        if line.startswith("host:"):
            return line.split(":", 1)[1].strip() or None
    return None


def _looks_like_cargo_target_dir(path: Path) -> bool:
    """Confirm a candidate host-triple directory actually holds Cargo build outputs."""
    markers = ("debug", "release", "release-fast", "dist", ".rustc_info.json", "CACHEDIR.TAG")
    return any((path / marker).exists() for marker in markers)


def _is_temp_packaging_dir(name: str) -> bool:
    return name in TEMP_CHECK_NAMES or any(name.startswith(p) for p in TEMP_CHECK_PREFIXES)


def _obsolete_host_triple_dirs(target: Path, host_triple: str | None) -> list[Path]:
    """Return only the obsolete current-host triple target directory, never nonhost targets or report dirs."""
    if not host_triple:
        return []
    candidate = target / host_triple
    if candidate.is_dir() and _looks_like_cargo_target_dir(candidate):
        return [candidate]
    return []


def _dir_size_dedup(root: Path) -> tuple[int, int]:
    """Return (deduplicated_bytes, file_count) walking `root` without following symlinks."""
    seen: set[tuple[int, int]] = set()
    total = 0
    files = 0
    if not root.exists():
        return 0, 0
    for dirpath, _dirnames, filenames in os.walk(root, followlinks=False):
        for name in filenames:
            full = Path(dirpath) / name
            try:
                st = full.lstat()
            except OSError:
                continue
            files += 1
            key = (st.st_dev, st.st_ino)
            if key not in seen:
                seen.add(key)
                total += st.st_size
    return total, files


def _fmt_bytes(num: int) -> str:
    value = float(num)
    for unit in ("B", "KiB", "MiB", "GiB", "TiB"):
        if value < 1024.0 or unit == "TiB":
            return f"{value:.2f} {unit}"
        value /= 1024.0
    return f"{num} B"


def _cargo_is_active(target: Path) -> bool:
    """Fail-closed check that refuses cleanup when Cargo/rustc runs or process inspection fails."""
    ps_bin = os.environ.get("WYRD_RUST_DISK_PS_BIN", "ps")
    try:
        out = subprocess.check_output([ps_bin, "-eo", "pid=,args="], text=True)
    except (OSError, subprocess.CalledProcessError) as exc:
        raise RuntimeError(
            f"cannot verify whether Cargo is idle (process inspection via `{ps_bin}` failed: {exc})"
        ) from exc
    if not out.strip():
        raise RuntimeError(
            f"cannot verify whether Cargo is idle (process inspection via `{ps_bin}` returned empty output)"
        )
    me = os.getpid()
    markers = (str(REPO_ROOT), str(target))
    for line in out.splitlines():
        parts = line.strip().split(None, 1)
        if len(parts) != 2:
            continue
        pid_str, args = parts
        try:
            pid = int(pid_str)
        except ValueError:
            continue
        if pid == me:
            continue
        cmd0 = Path(args.split()[0]).name
        if cmd0 in ("cargo", "rustc", "rustdoc", "cargo-nextest", "maturin"):
            if any(marker in args for marker in markers) or cmd0 == "cargo":
                return True
    return False


def _inspect_profile_dir(profile_dir: Path) -> None:
    size, files = _dir_size_dedup(profile_dir)
    inc_size, _ = _dir_size_dedup(profile_dir / "incremental")
    deps_dir = profile_dir / "deps"

    stem_hashes: dict[str, set[str]] = defaultdict(set)
    if deps_dir.is_dir():
        for entry in deps_dir.iterdir():
            name = entry.name
            if not name.startswith("lib"):
                continue
            base = name.split(".", 1)[0]
            if "-" not in base:
                continue
            stem, digest = base.rsplit("-", 1)
            if len(digest) >= 8:
                stem_hashes[stem].add(digest)
    dups = sorted(
        ((stem, len(hashes)) for stem, hashes in stem_hashes.items() if len(hashes) > 1),
        key=lambda item: (-item[1], item[0]),
    )

    executables: list[tuple[int, str]] = []
    if profile_dir.is_dir():
        for entry in profile_dir.iterdir():
            if entry.is_file() and os.access(entry, os.X_OK) and not entry.name.endswith(".d"):
                try:
                    executables.append((entry.stat().st_size, entry.name))
                except OSError:
                    pass
    executables.sort(reverse=True)

    print(
        f"  {profile_dir.name:<26} {_fmt_bytes(size):>10} ({files} files, incremental={_fmt_bytes(inc_size)})"
    )
    if dups:
        top = ", ".join(f"{stem}x{count}" for stem, count in dups[:8])
        print(f"    historical+active cached dep hashes ({len(dups)} crates): {top}")
    if executables:
        top_exes = ", ".join(f"{name}={_fmt_bytes(sz)}" for sz, name in executables[:6])
        print(f"    executables: {top_exes}")


def cmd_inspect(target: Path) -> int:
    if not target.exists():
        print(f"target directory does not exist: {target}")
        return 0
    host_triple = _detect_host_triple()
    total, total_files = _dir_size_dedup(target)
    print(f"Rust target root: {target}")
    print(f"Host triple: {host_triple or 'unknown'}")
    print(f"Total deduplicated disk: {_fmt_bytes(total)} ({total_files} files)")
    print("\nTop-level directories:")
    for child in sorted(target.iterdir()):
        if not child.is_dir():
            continue
        _inspect_profile_dir(child)

    obsolete_triples = _obsolete_host_triple_dirs(target, host_triple)
    temp_dirs = [
        child for child in sorted(target.iterdir()) if child.is_dir() and _is_temp_packaging_dir(child.name)
    ]

    print("\nObsolete host-triple directories:")
    if obsolete_triples:
        for triple_dir in obsolete_triples:
            sz, _ = _dir_size_dedup(triple_dir)
            print(f"  {triple_dir} ({_fmt_bytes(sz)})")
    else:
        print("  none")

    print("\nTemporary packaging/check directories:")
    if temp_dirs:
        for temp_dir in temp_dirs:
            sz, _ = _dir_size_dedup(temp_dir)
            print(f"  {temp_dir} ({_fmt_bytes(sz)})")
    else:
        print("  none")
    return 0


def _require_idle_cargo(target: Path) -> None:
    try:
        active = _cargo_is_active(target)
    except RuntimeError as exc:
        raise SystemExit(f"Refusing to clean target/: {exc}") from exc
    if active:
        raise SystemExit(
            "Refusing to clean target/ while a Cargo or rustc process is active. "
            "Wait for active builds to finish and rerun."
        )


def cmd_clean_stale(target: Path) -> int:
    _require_idle_cargo(target)
    if not target.exists():
        print(f"nothing to clean: {target} does not exist")
        return 0
    host_triple = _detect_host_triple()
    candidates = _obsolete_host_triple_dirs(target, host_triple) + [
        child for child in sorted(target.iterdir()) if child.is_dir() and _is_temp_packaging_dir(child.name)
    ]
    removed: list[tuple[Path, int]] = []
    seen: set[Path] = set()
    for path in candidates:
        if path in seen or not path.exists():
            continue
        seen.add(path)
        sz, _ = _dir_size_dedup(path)
        shutil.rmtree(path)
        removed.append((path, sz))
    if not removed:
        print("clean:rust:stale: no obsolete host-triple or temporary packaging target directories found")
        return 0
    total = sum(sz for _, sz in removed)
    for path, sz in removed:
        print(f"removed {path} ({_fmt_bytes(sz)})")
    print(f"clean:rust:stale: reclaimed {_fmt_bytes(total)}")
    return 0


def cmd_clean_fast(target: Path) -> int:
    _require_idle_cargo(target)
    if not target.exists():
        print(f"nothing to clean: {target} does not exist")
        return 0
    candidates = [target / name for name in FAST_CACHE_NAMES if (target / name).is_dir()] + [
        child for child in sorted(target.iterdir()) if child.is_dir() and _is_temp_packaging_dir(child.name)
    ]
    removed: list[tuple[Path, int]] = []
    seen: set[Path] = set()
    for path in candidates:
        if path in seen or not path.exists():
            continue
        seen.add(path)
        sz, _ = _dir_size_dedup(path)
        shutil.rmtree(path)
        removed.append((path, sz))
    if not removed:
        print("clean:rust:fast: no release-fast/profiling/temp caches found (ordinary target/debug preserved)")
        return 0
    total = sum(sz for _, sz in removed)
    for path, sz in removed:
        print(f"removed {path} ({_fmt_bytes(sz)})")
    print(f"clean:rust:fast: reclaimed {_fmt_bytes(total)} (ordinary target/debug preserved)")
    return 0


def cmd_clean_test_binaries(target: Path) -> int:
    """Remove finished test executables from debug/deps, which Cargo relinks when a later command needs one.

    Cargo hardlinks each `[[bin]]` from deps/ into debug/, so a link count of one marks an executable
    nothing outside deps/ uses.
    """
    _require_idle_cargo(target)
    deps = target / "debug" / "deps"
    if not deps.is_dir():
        print(f"nothing to clean: {deps} does not exist")
        return 0
    removed = 0
    reclaimed = 0
    for path in sorted(deps.iterdir()):
        if not HASHED_EXECUTABLE.fullmatch(path.name):
            continue
        st = path.lstat()
        if stat.S_ISREG(st.st_mode) and st.st_nlink == 1 and st.st_mode & 0o111:
            path.unlink()
            removed += 1
            reclaimed += st.st_size
    free = shutil.disk_usage(target).free
    print(
        f"clean-test-binaries: removed {removed} test binaries, "
        f"reclaimed {_fmt_bytes(reclaimed)}, {_fmt_bytes(free)} free"
    )
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("inspect", "clean-stale", "clean-fast", "clean-test-binaries"))
    args = parser.parse_args()
    target = _target_root()
    if args.action == "inspect":
        return cmd_inspect(target)
    if args.action == "clean-stale":
        return cmd_clean_stale(target)
    if args.action == "clean-test-binaries":
        return cmd_clean_test_binaries(target)
    return cmd_clean_fast(target)


if __name__ == "__main__":
    raise SystemExit(main())
