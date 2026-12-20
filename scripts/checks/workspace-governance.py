#!/usr/bin/env python3
"""Workspace-wide Rust governance: [lints] workspace = true and 2,500-line ratchet."""

from __future__ import annotations

import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path

MAX_LINES = 2500
RATCHET_EPOCH = "9a627388d5b593aef90a57bc01b39c0b3e27997b"
GENERATED_MANIFEST = "crates/shared/workspace-hack/Cargo.toml"
GOVERNED_ROOTS = ("crates", "sdks", "examples")


class GovernanceError(RuntimeError):
    """Fatal governance check error (missing CI base or failed git command)."""


def run_git(*args: str, ok_codes: tuple[int, ...] = (0,)) -> subprocess.CompletedProcess[bytes]:
    try:
        proc = subprocess.run(["git", *args], capture_output=True, check=False)
    except OSError as exc:
        raise GovernanceError(f"failed to execute git {' '.join(args)}: {exc}") from exc
    if proc.returncode not in ok_codes:
        err = proc.stderr.decode("utf-8", errors="replace").strip()
        raise GovernanceError(f"git {' '.join(args)} failed (exit {proc.returncode}): {err}")
    return proc


def git_paths(*args: str) -> list[str]:
    return [os.fsdecode(p) for p in run_git(*args).stdout.split(b"\x00") if p]


def count_lines(raw: bytes) -> int:
    return len(raw.splitlines())


def resolve_base_ref(epoch: str = RATCHET_EPOCH) -> str:
    in_ci = os.environ.get("CI", "").lower() == "true" or os.environ.get("GITHUB_ACTIONS", "").lower() == "true"
    override = os.environ.get("WYRD_GOVERNANCE_BASE_REF", "").strip()
    change_base = os.environ.get("WYRD_CHANGE_BASE", "").strip()
    gh_base = os.environ.get("GITHUB_BASE_REF", "").strip()

    explicit = False
    target: str | None = None
    if override:
        explicit, target = True, override
    elif change_base:
        if re.fullmatch(r"0+", change_base):
            parent = run_git("rev-parse", "--verify", "--quiet", "HEAD~1^{commit}", ok_codes=(0, 1))
            if parent.returncode == 0:
                target = parent.stdout.decode().strip()
            elif in_ci:
                raise GovernanceError("CI all-zero WYRD_CHANGE_BASE requires HEAD~1 to exist")
        else:
            target = change_base
    elif gh_base:
        target = f"origin/{gh_base}"
    elif run_git("show-ref", "--verify", "--quiet", "refs/remotes/origin/main", ok_codes=(0, 1)).returncode == 0:
        target = "origin/main"

    if target is not None:
        resolved = run_git("rev-parse", "--verify", f"{target}^{{commit}}").stdout.decode().strip()
        base_ref = run_git("merge-base", "HEAD", resolved).stdout.decode().strip()
    elif in_ci:
        raise GovernanceError("CI requires a resolvable base ref (fetch-depth: 0 or WYRD_GOVERNANCE_BASE_REF)")
    else:
        base_ref = run_git("rev-parse", "--verify", "HEAD^{commit}").stdout.decode().strip()

    if not explicit and epoch:
        if run_git("rev-parse", "--verify", "--quiet", f"{epoch}^{{commit}}", ok_codes=(0, 1)).returncode == 0:
            if (
                run_git("merge-base", "--is-ancestor", base_ref, epoch, ok_codes=(0, 1)).returncode == 0
                and run_git("merge-base", "--is-ancestor", epoch, "HEAD", ok_codes=(0, 1)).returncode == 0
            ):
                base_ref = epoch
    return base_ref


def check_manifest_bytes(rel: str, tag: str, raw: bytes, violations: list[str]) -> bool:
    try:
        data = tomllib.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, tomllib.TOMLDecodeError) as exc:
        violations.append(f"failed to parse {rel}{tag}: {exc}")
        return True
    if "package" not in data:
        return False
    lints = data.get("lints")
    if not (isinstance(lints, dict) and lints.get("workspace") is True):
        violations.append(f"missing [lints] workspace = true in {rel}{tag}")
    return True


def check_manifests(violations: list[str]) -> int:
    cached = set(git_paths("ls-files", "-z", "--cached", "--", *GOVERNED_ROOTS))
    untracked = set(git_paths("ls-files", "-z", "--others", "--exclude-standard", "--", *GOVERNED_ROOTS))
    staged_changed = set(git_paths("diff", "--cached", "--name-only", "--no-renames", "-z", "--diff-filter=ACMR", "HEAD", "--", *GOVERNED_ROOTS))
    checked = 0
    for rel in sorted(cached | untracked):
        if rel == GENERATED_MANIFEST or not (rel == "Cargo.toml" or rel.endswith("/Cargo.toml")):
            continue
        path = Path(rel)
        wt_raw = path.read_bytes() if path.is_file() else None
        need_staged = (rel in staged_changed) or (rel in cached and wt_raw is None)
        staged_raw = run_git("show", f":{rel}").stdout if need_staged else None
        if staged_raw is None and wt_raw is None:
            continue
        if staged_raw is not None and wt_raw is not None and staged_raw == wt_raw:
            if check_manifest_bytes(rel, "", wt_raw, violations):
                checked += 1
            continue
        saw_pkg = False
        if staged_raw is not None:
            saw_pkg = check_manifest_bytes(rel, " [staged]", staged_raw, violations) or saw_pkg
        if wt_raw is not None:
            wt_tag = " [working tree]" if staged_raw is not None else ""
            saw_pkg = check_manifest_bytes(rel, wt_tag, wt_raw, violations) or saw_pkg
        if saw_pkg:
            checked += 1
    return checked


def check_rust_ratchet(base_ref: str, violations: list[str]) -> int:
    staged = set(git_paths("diff", "--cached", "--name-only", "--no-renames", "-z", "--diff-filter=ACMR", base_ref, "--", *GOVERNED_ROOTS))
    worktree = set(git_paths("diff", "--name-only", "--no-renames", "-z", "--diff-filter=ACMR", base_ref, "--", *GOVERNED_ROOTS))
    untracked = set(git_paths("ls-files", "-z", "--others", "--exclude-standard", "--", *GOVERNED_ROOTS))

    checked = 0
    for rel in sorted(p for p in (staged | worktree | untracked) if p.endswith(".rs")):
        path = Path(rel)
        staged_lines = count_lines(run_git("show", f":{rel}").stdout) if rel in staged else None
        wt_lines = count_lines(path.read_bytes()) if path.is_file() else None
        if staged_lines is None and wt_lines is None:
            continue
        checked += 1
        if staged_lines is not None and wt_lines is not None:
            snaps = [("", wt_lines)] if staged_lines == wt_lines else [(" [staged]", staged_lines), (" [working tree]", wt_lines)]
        else:
            snaps = [(" [staged]", staged_lines)] if staged_lines is not None else [("", wt_lines)]
        oversized = [(tag, n) for tag, n in snaps if n is not None and n > MAX_LINES]
        if not oversized:
            continue
        in_base = bool(run_git("ls-tree", "-z", base_ref, "--", rel).stdout)
        base_lines = count_lines(run_git("show", f"{base_ref}:{rel}").stdout) if in_base else None
        for tag, cur in oversized:
            if base_lines is None:
                violations.append(f"{rel}{tag} new file exceeds {MAX_LINES}-line ceiling ({cur} lines)")
            elif base_lines <= MAX_LINES:
                violations.append(f"{rel}{tag} grew past {MAX_LINES}-line ceiling ({base_lines} -> {cur})")
            elif cur > base_lines:
                violations.append(f"{rel}{tag} oversized file grew ({base_lines} -> {cur}; ceiling {MAX_LINES})")
    return checked


def run_governance(epoch: str = RATCHET_EPOCH) -> tuple[int, str]:
    repo_root = os.fsdecode(run_git("rev-parse", "--show-toplevel").stdout.rstrip(b"\r\n"))
    old_cwd = os.getcwd()
    os.chdir(repo_root)
    try:
        base_ref = resolve_base_ref(epoch=epoch)
        has_root = any(Path(d).is_dir() for d in GOVERNED_ROOTS) or bool(
            git_paths("ls-files", "-z", "--cached", "--", *GOVERNED_ROOTS)
        )
        if not has_root:
            raise GovernanceError("no crates/, sdks/, or examples/ root found")
        violations: list[str] = []
        manifests = check_manifests(violations)
        rs_files = check_rust_ratchet(base_ref, violations)
        if violations:
            lines = [f"lint:workspace:governance: FAIL {v}" for v in violations]
            lines.append(f"lint:workspace:governance: {len(violations)} governance violation(s) found (base={base_ref[:12]})")
            return 1, "\n".join(lines)
        return 0, f"lint:workspace:governance: OK (manifests={manifests}, changed_rs={rs_files}, base={base_ref[:12]}, ceiling={MAX_LINES})"
    finally:
        os.chdir(old_cwd)


def main() -> int:
    try:
        code, msg = run_governance()
    except GovernanceError as exc:
        print(f"lint:workspace:governance: {exc}", file=sys.stderr)
        return 1
    print(msg, file=sys.stdout if code == 0 else sys.stderr)
    return code


if __name__ == "__main__":
    raise SystemExit(main())
