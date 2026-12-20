#!/usr/bin/env python3
"""Self-contained negative-control tests for scripts/checks/workspace-governance.py."""

from __future__ import annotations

import importlib.util
import os
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("workspace-governance.py")


def load_gov_module():
    spec = importlib.util.spec_from_file_location("workspace_governance", SCRIPT)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def write_lines(path: Path, count: int, trailing_newline: bool = True) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    body = "\n".join("// line" for _ in range(count))
    if trailing_newline and count > 0:
        body += "\n"
    path.write_text(body, encoding="utf-8")


def git(repo: Path, *args: str) -> str:
    cmd = ["git", "-C", str(repo)]
    if args and args[0] == "commit":
        cmd += ["-c", "user.name=Test", "-c", "user.email=test@example.com"]
    cmd += list(args)
    proc = subprocess.run(cmd, capture_output=True, text=True, check=True)
    return proc.stdout.strip()


def run_cli(repo: Path, extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    env = {
        k: v for k, v in os.environ.items()
        if k not in ("CI", "GITHUB_ACTIONS", "GITHUB_BASE_REF", "WYRD_CHANGE_BASE", "WYRD_GOVERNANCE_BASE_REF")
    }
    if extra_env:
        env.update(extra_env)
    return subprocess.run([sys.executable, str(SCRIPT)], cwd=repo, env=env, capture_output=True, text=True)


def assert_pass(label: str, proc: subprocess.CompletedProcess[str]) -> None:
    assert proc.returncode == 0, f"[{label}] expected pass, got {proc.returncode}:\n{proc.stdout}\n{proc.stderr}"


def assert_fail(label: str, proc: subprocess.CompletedProcess[str], needle: str) -> None:
    out = f"{proc.stdout}\n{proc.stderr}"
    assert proc.returncode != 0, f"[{label}] expected failure, got pass:\n{out}"
    assert needle in out, f"[{label}] missing {needle!r} in:\n{out}"


def init_base_repo(repo: Path) -> None:
    git(repo, "init", "-q")
    (repo / "crates/demo/src").mkdir(parents=True)
    (repo / "crates/shared/workspace-hack").mkdir(parents=True)
    (repo / "crates/demo/Cargo.toml").write_text('[package]\nname = "demo"\n\n[lints]\nworkspace = true\n')
    (repo / "crates/shared/workspace-hack/Cargo.toml").write_text('[package]\nname = "workspace-hack"\n')
    write_lines(repo / "crates/demo/src/big.rs", 2600)
    write_lines(repo / "crates/demo/src/edge.rs", 2500)
    git(repo, "add", "-A")
    git(repo, "commit", "-q", "-m", "base")
    git(repo, "update-ref", "refs/remotes/origin/main", "HEAD")


def test_ratchet_and_snapshots() -> None:
    with tempfile.TemporaryDirectory() as d:
        repo = Path(d)
        init_base_repo(repo)
        assert_pass("baseline", run_cli(repo))

        # 1. Unterminated 2,500-line file passes; unterminated 2,501-line file fails.
        new_big = repo / "crates/demo/src/new_big.rs"
        write_lines(new_big, 2500, trailing_newline=False)
        assert_pass("unterminated-2500", run_cli(repo))
        write_lines(new_big, 2501, trailing_newline=False)
        assert_fail("unterminated-2501", run_cli(repo), "new file exceeds 2500-line ceiling (2501 lines)")
        new_big.unlink()

        # 2. Growing existing 2,600-line file to 2,601 fails (committed).
        write_lines(repo / "crates/demo/src/big.rs", 2601)
        git(repo, "commit", "-qam", "grow")
        assert_fail("grow-2600-to-2601", run_cli(repo), "oversized file grew (2600 -> 2601")
        git(repo, "reset", "-q", "--hard", "origin/main")

        # 3. Shrinking existing 2,600-line file to 2,550 passes (committed).
        write_lines(repo / "crates/demo/src/big.rs", 2550)
        git(repo, "commit", "-qam", "shrink")
        assert_pass("shrink-2600-to-2550", run_cli(repo))
        git(repo, "reset", "-q", "--hard", "origin/main")

        # 4. Crossing 2,500 -> 2,501 fails.
        write_lines(repo / "crates/demo/src/edge.rs", 2501)
        assert_fail("cross-2500-to-2501", run_cli(repo), "grew past 2500-line ceiling (2500 -> 2501)")
        git(repo, "checkout", "-q", "--", "crates/demo/src/edge.rs")

        # 5. Staged growth masked by unstaged shrinkage (or revert to base) still fails.
        write_lines(repo / "crates/demo/src/big.rs", 2601)
        git(repo, "add", "crates/demo/src/big.rs")
        write_lines(repo / "crates/demo/src/big.rs", 2600)
        assert_fail("staged-masked-by-wt", run_cli(repo), "crates/demo/src/big.rs [staged] oversized file grew (2600 -> 2601")
        git(repo, "reset", "-q", "--hard", "origin/main")

        # 6. Deleting an oversized file passes; renaming oversized fails; paths with spaces work.
        git(repo, "rm", "-q", "crates/demo/src/big.rs")
        assert_pass("delete-oversized", run_cli(repo))
        git(repo, "reset", "-q", "--hard", "origin/main")

        git(repo, "mv", "crates/demo/src/big.rs", "crates/demo/src/moved big.rs")
        assert_fail("rename-with-spaces", run_cli(repo), "crates/demo/src/moved big.rs new file exceeds 2500-line ceiling (2600 lines)")
        git(repo, "reset", "-q", "--hard", "origin/main")

        # 7. Staged oversized .rs under a removed working-tree root dir (sdks/) still fails.
        staged_only = repo / "sdks/removed/src/huge.rs"
        write_lines(staged_only, 2501)
        git(repo, "add", "sdks/removed/src/huge.rs")
        shutil.rmtree(repo / "sdks")
        assert_fail("staged-removed-root", run_cli(repo), "sdks/removed/src/huge.rs [staged] new file exceeds 2500-line ceiling (2501 lines)")
        git(repo, "reset", "-q", "--hard", "origin/main")


def test_toml_manifest_cases() -> None:
    with tempfile.TemporaryDirectory() as d:
        repo = Path(d)
        init_base_repo(repo)
        bad = repo / "crates/bad/Cargo.toml"
        bad.parent.mkdir(parents=True)

        # Missing [lints] with spaced [ package ] header.
        bad.write_text('[ package ]\nname = "bad"\n')
        assert_fail("spaced-package", run_cli(repo), "missing [lints] workspace = true in crates/bad/Cargo.toml")

        # Multiline string decoy containing [lints]\nworkspace = true must still fail.
        bad.write_text('[package]\nname = "bad"\ndescription = """\n[lints]\nworkspace = true\n"""\n')
        assert_fail("multiline-decoy", run_cli(repo), "missing [lints] workspace = true in crates/bad/Cargo.toml")

        # workspace = false must fail.
        bad.write_text('[package]\nname = "bad"\n\n[lints]\nworkspace = false\n')
        assert_fail("workspace-false", run_cli(repo), "missing [lints] workspace = true in crates/bad/Cargo.toml")

        # Real [lints] with inline comment passes.
        bad.write_text('[ package ] # comment\nname = "bad"\n\n[ lints ] # inherited\nworkspace = true # ok\n')
        assert_pass("spaced-valid-toml", run_cli(repo))

        # Staged manifest missing [lints] masked by a valid working-tree file still fails.
        bad.write_text('[package]\nname = "bad"\n')
        git(repo, "add", "crates/bad/Cargo.toml")
        bad.write_text('[package]\nname = "bad"\n\n[lints]\nworkspace = true\n')
        assert_fail("staged-manifest-masked", run_cli(repo), "missing [lints] workspace = true in crates/bad/Cargo.toml [staged]")
        git(repo, "reset", "-q", "--hard", "origin/main")

        # Unstaged working-tree fix to an already-committed broken manifest passes.
        bad.parent.mkdir(parents=True, exist_ok=True)
        bad.write_text('[package]\nname = "bad"\n')
        git(repo, "add", "crates/bad/Cargo.toml")
        git(repo, "commit", "-qm", "broken manifest")
        assert_fail("committed-broken-manifest", run_cli(repo), "missing [lints] workspace = true in crates/bad/Cargo.toml")
        bad.write_text('[package]\nname = "bad"\n\n[lints]\nworkspace = true\n')
        assert_pass("unstaged-manifest-fix", run_cli(repo))
        git(repo, "reset", "-q", "--hard", "origin/main")


def test_ci_base_and_git_failure_and_epoch() -> None:
    with tempfile.TemporaryDirectory() as d:
        repo = Path(d)
        init_base_repo(repo)
        git(repo, "update-ref", "-d", "refs/remotes/origin/main")

        # Local non-CI without origin/main falls back to HEAD and passes.
        assert_pass("local-head-fallback", run_cli(repo))

        # CI without resolvable base ref (and all-zero WYRD_CHANGE_BASE on root commit) fails loudly.
        assert_fail("ci-missing-base", run_cli(repo, {"CI": "true"}), "CI requires a resolvable base ref")
        assert_fail("gha-missing-base", run_cli(repo, {"GITHUB_ACTIONS": "true"}), "CI requires a resolvable base ref")
        assert_fail("ci-zero-base-root", run_cli(repo, {"CI": "true", "WYRD_CHANGE_BASE": "0" * 40}), "all-zero WYRD_CHANGE_BASE requires HEAD~1")

        # All-zero WYRD_CHANGE_BASE with HEAD~1 catches committed oversized file even when origin/main == HEAD.
        write_lines(repo / "crates/demo/src/big.rs", 2601)
        git(repo, "commit", "-qam", "first-push grow")
        git(repo, "update-ref", "refs/remotes/origin/main", "HEAD")
        assert_fail(
            "zero-change-base-uses-parent",
            run_cli(repo, {"CI": "true", "WYRD_CHANGE_BASE": "0" * 40}),
            "oversized file grew (2600 -> 2601",
        )
        git(repo, "reset", "-q", "--hard", "HEAD~1")
        git(repo, "update-ref", "-d", "refs/remotes/origin/main")

        # Failing git enumeration (git diff AND independently git ls-files) fails loudly.
        real_git = subprocess.run(["which", "git"], capture_output=True, text=True, check=True).stdout.strip()
        fake_bin = repo / "fake-bin"
        fake_bin.mkdir()
        fake_git = fake_bin / "git"
        for subcmd in ("diff", "ls-files"):
            fake_git.write_text(f'#!/usr/bin/env sh\nif [ "$1" = "{subcmd}" ]; then echo "boom" >&2; exit 128; fi\nexec "{real_git}" "$@"\n')
            fake_git.chmod(fake_git.stat().st_mode | stat.S_IXUSR)
            assert_fail(f"git-{subcmd}-failure", run_cli(repo, {"PATH": f"{fake_bin}:{os.environ['PATH']}"}), f"git {subcmd}")

        # Epoch clamping: pre-epoch growth vs origin/main is clamped; post-epoch growth fails.
        git(repo, "update-ref", "refs/remotes/origin/main", "HEAD")
        write_lines(repo / "crates/demo/src/big.rs", 2650)
        git(repo, "commit", "-qam", "pre-epoch growth")
        epoch_sha = git(repo, "rev-parse", "HEAD")

        mod = load_gov_module()
        old_cwd = os.getcwd()
        os.chdir(repo)
        try:
            saved_env = {k: os.environ.pop(k, None) for k in ("CI", "GITHUB_ACTIONS", "GITHUB_BASE_REF", "WYRD_CHANGE_BASE", "WYRD_GOVERNANCE_BASE_REF")}
            try:
                code, msg = mod.run_governance(epoch=epoch_sha)
                assert code == 0 and f"base={epoch_sha[:12]}" in msg, f"epoch clamp failed: {code} {msg}"

                write_lines(repo / "crates/demo/src/big.rs", 2651)
                code, msg = mod.run_governance(epoch=epoch_sha)
                assert code == 1 and "oversized file grew (2650 -> 2651" in msg, f"post-epoch growth missed: {code} {msg}"
            finally:
                for k, v in saved_env.items():
                    if v is not None:
                        os.environ[k] = v
        finally:
            os.chdir(old_cwd)


def main() -> int:
    test_ratchet_and_snapshots()
    test_toml_manifest_cases()
    test_ci_base_and_git_failure_and_epoch()
    print("test-workspace-governance: OK (all negative-control cases passed)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
