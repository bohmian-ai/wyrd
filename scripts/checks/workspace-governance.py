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
from collections.abc import Collection
from pathlib import Path, PurePosixPath

MAX_LINES = 2500
RATCHET_EPOCH = "9a627388d5b593aef90a57bc01b39c0b3e27997b"
GENERATED_MANIFEST = "crates/shared/workspace-hack/Cargo.toml"
GOVERNED_ROOTS = ("crates", "sdks", "examples")
# Lints whose clippy.toml thresholds are opt-in per crate or file, with the group that also silences each.
CLIPPY_LINTS = {"cognitive_complexity": "nursery", "too_many_lines": "pedantic"}
CLIPPY_OPT_IN = f"#![warn({', '.join(f'clippy::{lint}' for lint in CLIPPY_LINTS)})]"

# Rust tokens whose text can imitate an attribute: comments, raw strings, strings, and char literals.
OPAQUE_TOKEN = re.compile(
    r"""//[^\n]*|/\*|\b(?:r|br|cr)(?P<hashes>#*)".*?"(?P=hashes)|"(?:\\.|[^"\\])*"|'(?:\\.[^']*|[^\\'])'""",
    re.DOTALL,
)
ATTRIBUTE = re.compile(r"#\s*(!?)\s*\[")
LINT_LEVEL = re.compile(r"\b(allow|expect|warn|deny)\s*\(([^()]*)\)")
MODULE_TOKEN = re.compile(
    r"""(?P<attr>#\s*!?\s*\[)|\bmod\s+(?P<name>\w+)\s*(?P<opener>[;{])"""
    r"""|\binclude\s*!\s*[(\[{]\s*"(?P<include>\d+)"\s*,?\s*[)\]}]|(?P<punct>[{};])"""
)
# `ident!(`, `ident![`, `ident!{`, and `macro_rules! name {`, but not `if !(...)`, whose `!` is an operator.
# `include!` stays visible because it loads a file into the module tree.
MACRO_CALL = re.compile(
    r"\b(?!(?:as|break|else|if|in|include|match|return|while)\b)[^\W\d]\w*\s*!\s*(?:[^\W\d]\w*\s*)?[(\[{]"
)
STRING_ESCAPE = re.compile(r"\\(?:x([0-9a-fA-F]{2})|u\{([0-9a-fA-F_]+)\}|\r?\n[ \t\r\n]*|(.))")
PATH_ATTRIBUTE = re.compile(r"""\bpath\s*=\s*"(\d+)\"""")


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


def mask_tokens(src: str) -> tuple[str, list[str]]:
    out: list[str] = []
    literals: list[str] = []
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
        if token[0].startswith("/"):
            out.append(" ")
        else:
            out.append(f'"{len(literals)}"')
            literals.append(token[0])
    out.append(src[pos:])
    return re.sub(r"\br#(?=[^\W\d])", "", "".join(out)), literals


def token_tree_end(src: str, start: int) -> int:
    """Return the position of the delimiter that closes the token tree opened just before `start`."""
    depth = 1
    for delim in re.compile(r"[()\[\]{}]").finditer(src, start):
        depth += 1 if delim[0] in "([{" else -1
        if not depth:
            return delim.start()
    return len(src)


def blank_macro_bodies(src: str) -> str:
    """Empty macro arguments and `macro_rules!` bodies: they are tokens, not live attributes or modules."""
    out: list[str] = []
    pos = 0
    while call := MACRO_CALL.search(src, pos):
        out.append(src[pos : call.end()])
        pos = token_tree_end(src, call.end())
    out.append(src[pos:])
    return "".join(out)


def string_value(literal: str) -> str:
    """Return the text a Rust string literal denotes."""
    prefix, _, rest = literal.partition('"')
    text = rest.rpartition('"')[0]
    if "r" in prefix:
        return text

    def decode(escape: re.Match[str]) -> str:
        digits = escape[1] or escape[2]
        if digits:
            return chr(int(digits.replace("_", ""), 16))
        # A line continuation captures nothing and denotes nothing.
        return {"n": "\n", "r": "\r", "t": "\t", "0": "\0"}.get(escape[3], escape[3] or "")

    return STRING_ESCAPE.sub(decode, text)


@functools.cache
def mask_rust(raw: bytes) -> tuple[str, list[str]]:
    """Return Rust source reduced to live tokens, and the literals it replaced.

    Comments become spaces, macro bodies are emptied, raw identifiers lose `r#`, and each string or char literal
    becomes `"<index>"`.
    """
    src = raw.decode("utf-8-sig", errors="replace")
    masked = mask_tokens(src)
    # Like rustc, treat a leading `#!` as a shebang unless `[` follows it, ignoring comments.
    if src.startswith("#!") and not ATTRIBUTE.match(masked[0]):
        masked = mask_tokens(src.partition("\n")[2])
    return blank_macro_bodies(masked[0]), masked[1]


def attribute_body(src: str, start: int) -> tuple[str, int]:
    """Return the text of the attribute whose `[` ends at `start`, and the position after its `]`."""
    end = token_tree_end(src, start)
    return src[start:end].strip(), end + 1


def module_targets(raw: bytes, rel: str, mod_dir: str) -> list[tuple[str, str]]:
    """Return each file `rel` may load through `mod` or `include!`, with the directory of that file's own modules.

    `mod_dir` is where `rel` looks for plain `mod name;` files; `#[path]` is relative to the file's directory, or
    to the inline module enclosing it. `#[cfg]` is ignored and a `cfg_attr` path adds an alternative, so every
    configuration's files are returned.
    """
    src, literals = mask_rust(raw)
    here = posixpath.dirname(rel)
    targets: list[tuple[str, str]] = []
    # Each scope holds the (`#[path]` base, plain module base) pairs its configurations allow.
    scopes = [[(here, mod_dir)]]
    fixed: list[str] = []
    conditional: list[str] = []
    pos = 0
    while token := MODULE_TOKEN.search(src, pos):
        pos = token.end()
        if token["attr"]:
            body, pos = attribute_body(src, pos)
            if path := PATH_ATTRIBUTE.fullmatch(body):
                fixed.append(string_value(literals[int(path[1])]))
            elif body.startswith("cfg_attr"):
                conditional += [string_value(literals[int(index)]) for index in PATH_ATTRIBUTE.findall(body)]
            continue
        if token["include"]:
            target = posixpath.normpath(f"{here}/{string_value(literals[int(token['include'])])}")
            targets.append((target, posixpath.dirname(target)))
        elif token["name"]:
            inline: list[tuple[str, str]] = []
            for path_dir, name_dir in scopes[-1]:
                explicit = [posixpath.normpath(f"{path_dir}/{path}") for path in fixed[:1] + conditional]
                default = [] if fixed else [f"{name_dir}/{token['name']}"]
                inline += [(directory, directory) for directory in explicit + default]
                if token["opener"] == ";":
                    targets += [(target, posixpath.dirname(target)) for target in explicit]
                    targets += [(f"{child}{suffix}", child) for child in default for suffix in (".rs", "/mod.rs")]
            if token["opener"] == "{":
                scopes.append(inline)
        elif token["punct"] == "{":
            scopes.append(scopes[-1])
        elif token["punct"] == "}" and len(scopes) > 1:
            scopes.pop()
        fixed, conditional = [], []
    return targets


@functools.cache
def clippy_policy(raw: bytes) -> tuple[bool, tuple[str, ...]]:
    """Return whether the leading inner attributes enable every CLIPPY_LINTS entry, and the lints the file suppresses.

    An item-level `#[expect]` is the documented exception and is not a suppression here.
    """
    src, _ = mask_rust(raw)
    enabled: set[str] = set()
    named: set[str] = set()
    grouped: set[str] = set()
    leading, pos = True, 0
    while attr := ATTRIBUTE.search(src, pos):
        inner = attr[1] == "!"
        leading = leading and inner and not src[pos : attr.start()].strip()
        body, pos = attribute_body(src, attr.end())
        for directive in LINT_LEVEL.finditer(body):
            level = directive[1]
            paths = {re.sub(r"\s", "", path) for path in directive[2].split(",")}
            lints = {lint for lint in CLIPPY_LINTS if f"clippy::{lint}" in paths}
            if level in ("warn", "deny"):
                # A cfg_attr-wrapped level is conditional, so it never counts as opting in.
                if leading and directive[0] == body:
                    enabled |= lints
                    grouped -= lints
            elif inner or level == "allow":
                # A group silences whole files only from an inner attribute; on an item it covers generated modules.
                groups = {n for n, group in CLIPPY_LINTS.items() if inner and paths & {f"clippy::{group}", "warnings"}}
                named |= lints
                grouped |= groups
                if leading:
                    enabled -= lints | groups
    return enabled == set(CLIPPY_LINTS), tuple(sorted(named | grouped))


class Snapshot:
    """Governed files as they stand in the git index or in the working tree."""

    def __init__(self, paths: set[str], *, index_only: Collection[str] = ()) -> None:
        """Read `index_only` paths from the git index and every other path from disk, where the two agree."""
        self.paths = paths
        self.index_only = index_only
        # Many changed files share crate roots and manifests; cache per snapshot, not per class.
        self.read = functools.cache(self._read)
        self.manifest = functools.cache(self._manifest)
        self.crate_roots = functools.cache(self._crate_roots)
        self.compiled_by = functools.cache(self._compiled_by)

    def _read(self, rel: str) -> bytes:
        return run_git("show", f":{rel}").stdout if rel in self.index_only else Path(rel).read_bytes()

    def _manifest(self, crate: str) -> dict:
        """Return a package manifest, or {} when absent, virtual, or unparsable (reported by check_manifests)."""
        rel = f"{crate}/Cargo.toml"
        if rel not in self.paths:
            return {}
        try:
            data = tomllib.loads(self.read(rel).decode("utf-8"))
        except (UnicodeDecodeError, tomllib.TOMLDecodeError):
            return {}
        return data if "package" in data else {}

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

    def _compiled_by(self) -> dict[str, set[str]]:
        """Map each file to every crate root whose module tree reaches it, including the root itself."""
        targets = functools.cache(lambda rel, mod_dir: module_targets(self.read(rel), rel, mod_dir))
        owners: dict[str, set[str]] = {}
        for root in self.all_roots():
            pending, seen = [(root, posixpath.dirname(root))], set()
            while pending:
                node = pending.pop()
                if node in seen or node[0] not in self.paths:
                    continue
                seen.add(node)
                owners.setdefault(node[0], set()).add(root)
                pending += targets(*node)
        return owners

    def owning_roots(self, rel: str) -> set[str]:
        """Return the roots that compile `rel`.

        A file no module tree reaches (for example, one declared by a macro) answers to every root of its crate.
        """
        return self.compiled_by().get(rel) or self.crate_roots(self.owning_crate(rel) or "")


def clippy_violations(snapshot: Snapshot, changed: set[str], base_paths: set[str]) -> dict[str, str]:
    """Map each path in one snapshot that evades the Clippy opt-in to its failure message."""
    found: dict[str, str] = {}
    hack = posixpath.dirname(GENERATED_MANIFEST)
    crates = {posixpath.dirname(p) for p in snapshot.paths - base_paths if posixpath.basename(p) == "Cargo.toml"}
    new_roots = {root for crate in crates - {hack} for root in snapshot.crate_roots(crate)}
    changed_rs = {path for path in changed if path.endswith(".rs")}
    all_roots = snapshot.all_roots() if changed_rs else set()
    for rel in new_roots | changed_rs:
        crate = snapshot.owning_crate(rel)
        in_src = crate is not None and rel.startswith(f"{crate}/src/")
        if rel.startswith(f"{hack}/") or not (in_src or rel in new_roots | all_roots):
            continue
        opted_in, suppressed = clippy_policy(snapshot.read(rel))
        if suppressed:
            lints = ", ".join(f"clippy::{lint}" for lint in suppressed)
            found[rel] = f'suppresses {lints}; fix the function or use #[expect(<lint>, reason = "...")] on that item'
        elif rel in new_roots and not opted_in:
            found[rel] = f"new crate root must enable {CLIPPY_OPT_IN}"
        elif not opted_in:
            roots = snapshot.owning_roots(rel)
            missing = sorted(root for root in roots if not clippy_policy(snapshot.read(root))[0])
            if missing or not roots:
                where = " and ".join(root for root in missing if root != rel)
                where = f"this file or to {where}" if where else "this file"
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
    unstaged = set(git_paths("diff", "--name-only", "--no-renames", "-z", "--", *GOVERNED_ROOTS))
    staged = clippy_violations(Snapshot(cached, index_only=unstaged), staged_changed, base_paths)
    worktree = clippy_violations(Snapshot(on_disk), wt_changed & on_disk, base_paths)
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
