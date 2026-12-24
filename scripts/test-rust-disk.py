#!/usr/bin/env python3
"""Regression tests for scripts/rust-disk.py safety and fail-closed checks."""

from __future__ import annotations

import os
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / "scripts" / "rust-disk.py"


def _write_fake_ps(directory: Path, name: str, body: str) -> Path:
    ps_path = directory / name
    ps_path.write_text(f"#!/usr/bin/env bash\n{body}\n", encoding="utf-8")
    ps_path.chmod(ps_path.stat().st_mode | stat.S_IXUSR)
    return ps_path


def _run(action: str, target: Path, env_extra: dict[str, str]) -> subprocess.CompletedProcess[str]:
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(target)
    env["WYRD_RUST_DISK_HOST_TRIPLE"] = "x86_64-unknown-linux-gnu"
    env.update(env_extra)
    return subprocess.run(
        [sys.executable, str(SCRIPT), action],
        cwd=REPO_ROOT,
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )


def _seed_target(target: Path) -> None:
    (target / "debug" / "deps").mkdir(parents=True)
    (target / "debug" / "deps" / "keep.rlib").write_bytes(b"debug")
    (target / "release-fast").mkdir(parents=True)
    (target / "release-fast" / "keep.rlib").write_bytes(b"fast")
    (target / "bifrost-ingest-capacity").mkdir(parents=True)
    (target / "bifrost-ingest-capacity" / "report.json").write_text("{}", encoding="utf-8")
    (target / "aarch64-unknown-linux-gnu" / "debug").mkdir(parents=True)
    (target / "aarch64-unknown-linux-gnu" / "debug" / "cross.rlib").write_bytes(b"cross")
    (target / "x86_64-unknown-linux-gnu" / "debug").mkdir(parents=True)
    (target / "x86_64-unknown-linux-gnu" / "debug" / "stale.rlib").write_bytes(b"stale")
    (target / "napi-check.abc123").mkdir(parents=True)
    (target / "napi-check.abc123" / "tmp.rlib").write_bytes(b"napi")


def main() -> int:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        idle_ps = _write_fake_ps(root, "fake-ps-idle", "printf '1 /sbin/init\\n'")
        active_ps = _write_fake_ps(root, "fake-ps-active", "printf '99999 cargo build --locked\\n'")
        failing_ps = _write_fake_ps(root, "fake-ps-fail", "exit 1")
        empty_ps = _write_fake_ps(root, "fake-ps-empty", "true")

        # 1. Fail-closed on active Cargo and on ps failures.
        target_guard = root / "target-guard"
        _seed_target(target_guard)
        for label, ps_bin in [
            ("active-cargo", str(active_ps)),
            ("failing-ps", str(failing_ps)),
            ("empty-ps", str(empty_ps)),
            ("missing-ps", str(root / "does-not-exist-ps")),
        ]:
            res = _run("clean-stale", target_guard, {"WYRD_RUST_DISK_PS_BIN": ps_bin})
            assert res.returncode != 0, f"{label} should refuse cleanup: {res.stdout} {res.stderr}"
            assert (target_guard / "x86_64-unknown-linux-gnu").is_dir(), f"{label} deleted host triple"
            assert (target_guard / "napi-check.abc123").is_dir(), f"{label} deleted temp dir"

        # 2. clean-stale removes ONLY obsolete host triple + napi-check.* and preserves reports, nonhost, debug, release-fast.
        target_stale = root / "target-stale"
        _seed_target(target_stale)
        res = _run("clean-stale", target_stale, {"WYRD_RUST_DISK_PS_BIN": str(idle_ps)})
        assert res.returncode == 0, res.stderr
        assert not (target_stale / "x86_64-unknown-linux-gnu").exists(), "obsolete host triple must be removed"
        assert not (target_stale / "napi-check.abc123").exists(), "randomized napi-check dir must be removed"
        assert (target_stale / "bifrost-ingest-capacity" / "report.json").is_file(), "report dir must survive"
        assert (target_stale / "aarch64-unknown-linux-gnu" / "debug" / "cross.rlib").is_file(), "nonhost triple must survive"
        assert (target_stale / "debug" / "deps" / "keep.rlib").is_file(), "debug must survive"
        assert (target_stale / "release-fast" / "keep.rlib").is_file(), "release-fast must survive clean-stale"

        # 3. clean-fast removes release-fast and napi-check.* while preserving reports, nonhost, and debug.
        target_fast = root / "target-fast"
        _seed_target(target_fast)
        res = _run("clean-fast", target_fast, {"WYRD_RUST_DISK_PS_BIN": str(idle_ps)})
        assert res.returncode == 0, res.stderr
        assert not (target_fast / "release-fast").exists(), "release-fast must be removed"
        assert not (target_fast / "napi-check.abc123").exists(), "randomized napi-check dir must be removed"
        assert (target_fast / "bifrost-ingest-capacity" / "report.json").is_file(), "report dir must survive clean-fast"
        assert (target_fast / "aarch64-unknown-linux-gnu" / "debug" / "cross.rlib").is_file(), "nonhost triple must survive clean-fast"
        assert (target_fast / "debug" / "deps" / "keep.rlib").is_file(), "debug must survive clean-fast"

        # 4. clean-test-binaries removes only unshared hashed executables, and nothing while Cargo runs.
        target_tests = root / "target-tests"
        deps = target_tests / "debug" / "deps"
        deps.mkdir(parents=True)
        digest = "0123456789abcdef"
        test_binaries = {f"integration-{digest}", f"wyrd_server-{digest}"}
        kept_executables = {
            f"wyrd-{digest}",  # hardlinked into debug/ below
            f"libmacros-{digest}.so",
            f"libwyrd-{digest}.rlib",
            f"libwyrd-{digest}.rmeta",
            f"wyrd-{digest}.d",
            f"wyrd-{digest}.unit.rcgu.o",
            "short-0123456789abcde",
            "unhashed",
        }
        for name in test_binaries | kept_executables:
            (deps / name).write_bytes(b"x" * 1024)
            (deps / name).chmod(0o755)
        os.link(deps / f"wyrd-{digest}", target_tests / "debug" / "wyrd")
        plain = f"plain-{digest}"
        (deps / plain).write_bytes(b"data")
        (deps / plain).chmod(0o644)
        link = f"link-{digest}"
        (deps / link).symlink_to(deps / "unhashed")
        directory = f"directory-{digest}"
        (deps / directory).mkdir()
        kept = kept_executables | {plain, link, directory}

        res = _run("clean-test-binaries", target_tests, {"WYRD_RUST_DISK_PS_BIN": str(active_ps)})
        assert res.returncode != 0, "clean-test-binaries must refuse while Cargo is active"
        assert {p.name for p in deps.iterdir()} == kept | test_binaries, "a refused cleanup must delete nothing"

        res = _run("clean-test-binaries", target_tests, {"WYRD_RUST_DISK_PS_BIN": str(idle_ps)})
        assert res.returncode == 0, res.stderr
        assert {p.name for p in deps.iterdir()} == kept, "only unshared hashed executables may be removed"
        assert (target_tests / "debug" / "wyrd").is_file(), "the uplifted binary must survive"
        assert "removed 2 test binaries, reclaimed 2.00 KiB, " in res.stdout, res.stdout
        assert res.stdout.rstrip().endswith(" free"), res.stdout

        print("rust-disk regression tests: PASS")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
