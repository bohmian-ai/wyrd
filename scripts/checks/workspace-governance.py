#!/usr/bin/env python3
"""Workspace-wide Rust governance: lint inheritance, 2,500-line ratchet, Clippy complexity opt-in."""

from __future__ import annotations

import functools
import os
import posixpath
import re
import subprocess
import sys
import tomllib
from pathlib import Path, PurePosixPath

MAX_LINES = 2500
RATCHET_EPOCH = "9a627388d5b593aef90a57bc01b39c0b3e27997b"
GENERATED_MANIFEST = "crates/shared/workspace-hack/Cargo.toml"
GOVERNED_ROOTS = ("crates", "sdks", "examples")
# Lints whose clippy.toml thresholds are opt-in per package or file, and the groups that would silence them file-wide.
CLIPPY_LINTS = ("clippy::cognitive_complexity", "clippy::too_many_lines")
SILENCING_GROUPS = ("clippy::all", "clippy::nursery", "clippy::pedantic", "warnings")
CLIPPY_OPT_IN = f"#![warn({', '.join(CLIPPY_LINTS)})]"

# Rust tokens whose text can imitate an attribute: comments, raw strings, strings, and char literals.
OPAQUE_TOKEN = re.compile(
    r"""//[^\n]*|/\*|\b(?:r|br|cr)(?P<hashes>#*)".*?"(?P=hashes)|"(?:\\.|[^"\\])*"|'(?:\\.[^']*|[^\\'])'""",
    re.DOTALL,
)
ATTRIBUTE = re.compile(r"#\s*(!?)\s*\[")
LINT_LEVEL = re.compile(r"\b(allow|expect|warn|deny)\s*\(([^()]*)\)")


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

    if (
        not explicit
        and epoch
        and run_git("rev-parse", "--verify", "--quiet", f"{epoch}^{{commit}}", ok_codes=(0, 1)).returncode == 0
        and run_git("merge-base", "--is-ancestor", base_ref, epoch, ok_codes=(0, 1)).returncode == 0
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


def mask_tokens(src: str) -> str:
    out: list[str] = []
    pos = 0
    while token := OPAQUE_TOKEN.search(src, pos):
        out.append(src[pos : token.start()])
        pos = token.end()
        if token[0] == "/*":
            depth = 1
            while depth and (delim := re.compile(r"/\*|\*/").search(src, pos)):
                depth += 1 if delim[0] == "/*" else -1
                pos = delim.end()
            if depth:
                pos = len(src)
        out.append(" " if token[0].startswith("/") else '""')
    out.append(src[pos:])
    return re.sub(r"\br#(?=[^\W\d])", "", "".join(out))


def mask_rust(raw: bytes) -> str:
    """Return Rust source with comments blanked, literals emptied, and `r#` dropped from raw identifiers."""
    src = raw.decode("utf-8-sig", errors="replace")
    masked = mask_tokens(src)
    # Like rustc, treat a leading `#!` as a shebang unless `[` follows it, ignoring comments.
    if src.startswith("#!") and not ATTRIBUTE.match(masked):
        masked = mask_tokens(src.partition("\n")[2])
    return masked


def attribute_end(src: str, start: int) -> int:
    """Return the position after the `]` closing the attribute whose `[` ends at `start`."""
    depth, pos = 1, start
    while depth and pos < len(src):
        depth += {"[": 1, "]": -1}.get(src[pos], 0)
        pos += 1
    return pos


@functools.cache
def clippy_policy(raw: bytes) -> tuple[bool, tuple[str, ...]]:
    """Return whether the leading inner attributes enable every CLIPPY_LINTS entry, and what the file suppresses.

    Suppression is lexical: an attribute counts wherever its tokens appear, macro bodies included, because a macro may
    emit it as live code. An item-level `#[expect]` is the documented exception and is not a suppression here.
    """
    src = mask_rust(raw)
    enabled: set[str] = set()
    suppressed: set[str] = set()
    in_header, outermost_end = True, 0
    for attr in ATTRIBUTE.finditer(src):
        inner = attr[1] == "!"
        end = attribute_end(src, attr.end())
        nested = attr.start() < outermost_end
        if not nested:
            in_header = in_header and inner and not src[outermost_end : attr.start()].strip()
            outermost_end = end
        leading = in_header and not nested
        body = src[attr.end() : end - 1].strip()
        # Attributes nested in this one's arguments are visited separately, under their own `!`.
        while child := ATTRIBUTE.search(body):
            body = f"{body[: child.start()]} {body[attribute_end(body, child.end()) :]}"
        for directive in LINT_LEVEL.finditer(body):
            level = directive[1]
            paths = {re.sub(r"\s", "", path) for path in directive[2].split(",")}
            if level in ("warn", "deny"):
                # A cfg_attr-wrapped level is conditional, so it never counts as opting in.
                if leading and directive[0] == body:
                    enabled |= paths.intersection(CLIPPY_LINTS)
            elif inner or level == "allow":
                # A group on one item may cover generated code; only an inner attribute silences a whole file or module.
                silenced = paths.intersection(CLIPPY_LINTS + SILENCING_GROUPS if inner else CLIPPY_LINTS)
                suppressed |= silenced
                if leading and silenced:
                    enabled.clear()
    return enabled == set(CLIPPY_LINTS), tuple(sorted(suppressed))


def parse_package(raw: bytes) -> dict:
    """Return a package manifest, or {} when it is virtual or unparsable (reported by check_manifests)."""
    try:
        data = tomllib.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, tomllib.TOMLDecodeError):
        return {}
    return data if "package" in data else {}


class Snapshot:
    """Governed files as they stand in the git index or in the working tree."""

    def __init__(self, paths: set[str], *, staged: bool) -> None:
        self.paths = paths
        self.staged = staged
        # Many changed files share crate roots and manifests; cache per snapshot, not per class.
        self.read = functools.cache(self._read)
        self.manifest = functools.cache(self._manifest)
        self.crate_roots = functools.cache(self._crate_roots)

    def _read(self, rel: str) -> bytes:
        return run_git("show", f":{rel}").stdout if self.staged else Path(rel).read_bytes()

    def _manifest(self, crate: str) -> dict:
        rel = f"{crate}/Cargo.toml"
        return parse_package(self.read(rel)) if rel in self.paths else {}

    def owning_crate(self, rel: str) -> str | None:
        return next((str(d) for d in PurePosixPath(rel).parents if self.manifest(str(d))), None)

    def _crate_roots(self, crate: str) -> set[str]:
        """Return the crate's existing lib and bin roots, wherever the manifest declares them."""
        data = self.manifest(crate)
        if not data:
            return set()
        declared = [data.get("lib", {}).get("path", "src/lib.rs")]
        for target in data.get("bin", []):
            name = target.get("name")
            inferred = [f"src/bin/{name}.rs", f"src/bin/{name}/main.rs"]
            if name == data["package"].get("name"):
                inferred.append("src/main.rs")
            declared += [target["path"]] if "path" in target else inferred
        roots = {posixpath.normpath(f"{crate}/{path}") for path in declared} & self.paths
        if data["package"].get("autobins", True):
            auto = re.compile(re.escape(f"{crate}/src/") + r"(?:main\.rs|bin/[^/]+\.rs|bin/[^/]+/main\.rs)")
            roots |= {path for path in self.paths if auto.fullmatch(path)}
        return roots

    def all_roots(self) -> set[str]:
        crates = {posixpath.dirname(path) for path in self.paths if posixpath.basename(path) == "Cargo.toml"}
        return {root for crate in crates for root in self.crate_roots(crate)}


def clippy_violations(snapshot: Snapshot, changed: set[str], base_ref: str, base_paths: set[str]) -> dict[str, str]:
    """Map each path in one snapshot that evades the Clippy opt-in to its failure message.

    A new or changed crate root must opt in itself. Any other changed `src/` file opts in itself or inherits from its
    package, which requires every lib and bin root of that package to opt in.
    """

    def in_base(manifest: str) -> bool:
        return manifest in base_paths and bool(parse_package(run_git("show", f"{base_ref}:{manifest}").stdout))

    found: dict[str, str] = {}
    hack = posixpath.dirname(GENERATED_MANIFEST)
    manifests = {path for path in changed if posixpath.basename(path) == "Cargo.toml"}
    new_crates = {posixpath.dirname(path) for path in manifests if not in_base(path)}
    new_roots = {root for crate in new_crates for root in snapshot.crate_roots(crate)}
    changed_rs = {path for path in changed if path.endswith(".rs")}
    roots = new_roots | (snapshot.all_roots() & changed_rs if changed_rs else set())
    for rel in roots | changed_rs:
        crate = snapshot.owning_crate(rel)
        in_src = crate is not None and rel.startswith(f"{crate}/src/")
        if rel.startswith(f"{hack}/") or not (in_src or rel in roots):
            continue
        opted_in, suppressed = clippy_policy(snapshot.read(rel))
        if suppressed:
            lints = ", ".join(suppressed)
            found[rel] = f'suppresses {lints}; fix the function or use #[expect(<lint>, reason = "...")] on that item'
        elif opted_in:
            continue
        elif rel in roots:
            kind = "new" if rel in new_roots else "changed"
            found[rel] = f"{kind} crate root must enable {CLIPPY_OPT_IN}"
        else:
            package_roots = snapshot.crate_roots(crate)
            missing = sorted(root for root in package_roots if not clippy_policy(snapshot.read(root))[0])
            if missing or not package_roots:
                where = f"this file or to {' and '.join(missing)}" if missing else "this file"
                found[rel] = f"changed without the Clippy opt-in; add {CLIPPY_OPT_IN} to {where}"
    return found


def check_clippy_opt_in(base_ref: str, violations: list[str]) -> None:
    diff = ("diff", "--name-only", "--no-renames", "-z", "--diff-filter=ACMR")
    cached = set(git_paths("ls-files", "-z", "--cached", "--", *GOVERNED_ROOTS))
    untracked = set(git_paths("ls-files", "-z", "--others", "--exclude-standard", "--", *GOVERNED_ROOTS))
    base_paths = set(git_paths("ls-tree", "-r", "--name-only", "-z", base_ref, "--", *GOVERNED_ROOTS))
    on_disk = {rel for rel in cached | untracked if Path(rel).is_file()}

    staged_changed = set(git_paths(*diff, "--cached", base_ref, "--", *GOVERNED_ROOTS))
    wt_changed = set(git_paths(*diff, base_ref, "--", *GOVERNED_ROOTS)) | untracked
    staged = clippy_violations(Snapshot(cached, staged=True), staged_changed, base_ref, base_paths)
    worktree = clippy_violations(Snapshot(on_disk, staged=False), wt_changed & on_disk, base_ref, base_paths)
    for rel in sorted(staged.keys() | worktree.keys()):
        if staged.get(rel) == worktree.get(rel):
            violations.append(f"{rel} {staged[rel]}")
            continue
        for tag, found in (("[staged]", staged), ("[working tree]", worktree)):
            if rel in found:
                violations.append(f"{rel} {tag} {found[rel]}")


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
        check_clippy_opt_in(base_ref, violations)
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
