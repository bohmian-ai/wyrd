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
OPT_IN = "#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]\n"
NOT_OPTED_IN = "changed without the Clippy opt-in"
ROOT_NOT_OPTED_IN = "changed crate root must enable"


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


def write_crate(crate: Path, files: dict[str, str], targets: str = "") -> None:
    files = {"Cargo.toml": f'[package]\nname = "{crate.name}"\n\n[lints]\nworkspace = true\n{targets}', **files}
    for rel, body in files.items():
        (crate / rel).parent.mkdir(parents=True, exist_ok=True)
        (crate / rel).write_text(body, encoding="utf-8")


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
    return subprocess.run([sys.executable, str(SCRIPT)], check=False, cwd=repo, env=env, capture_output=True, text=True)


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
    (repo / "crates/demo/src/lib.rs").write_text(OPT_IN)
    write_lines(repo / "crates/demo/src/big.rs", 2600)
    write_lines(repo / "crates/demo/src/edge.rs", 2500)
    write_crate(repo / "crates/legacy", {"src/lib.rs": "mod work;\n", "src/work.rs": "fn work() {}\n"})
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


def test_clippy_opt_in_new_crate() -> None:
    with tempfile.TemporaryDirectory() as d:
        repo = Path(d)
        init_base_repo(repo)
        fresh = repo / "crates/fresh"

        write_crate(fresh, {"src/lib.rs": "mod work;\n", "src/work.rs": OPT_IN})
        assert_fail("new-crate-missing", run_cli(repo), "crates/fresh/src/lib.rs [working tree] new crate root must enable")
        write_crate(fresh, {"src/lib.rs": f"{OPT_IN}mod work;\n", "src/work.rs": "fn work() {}\n"})
        assert_pass("new-crate-opted-in", run_cli(repo))

        # Every root counts: an opted-in lib does not cover a declared or auto-discovered bin.
        write_crate(fresh, {"src/tool/entry.rs": "fn main() {}\n"}, '\n[[bin]]\nname = "tool"\npath = "src/tool/entry.rs"\n')
        assert_fail("new-crate-declared-bin", run_cli(repo), "crates/fresh/src/tool/entry.rs [working tree] new crate root must enable")
        write_crate(fresh, {"src/tool/entry.rs": OPT_IN, "src/bin/auto.rs": "fn main() {}\n"})
        assert_fail("new-crate-auto-bin", run_cli(repo), "crates/fresh/src/bin/auto.rs [working tree] new crate root must enable")

        # autobins = false leaves src/bin files that no target declares as ordinary modules of the lib.
        manifest = fresh / "Cargo.toml"
        manual = manifest.read_text().replace("[lints]", "autobins = false\n\n[lints]")
        manifest.write_text(manual)
        assert_pass("autobins-off", run_cli(repo))
        manifest.write_text(f'{manual}\n[[bin]]\nname = "auto"\n')
        assert_fail("autobins-off-declared", run_cli(repo), "crates/fresh/src/bin/auto.rs [working tree] new crate root must enable")
        shutil.rmtree(fresh)

        # Declared roots outside src/ are enforced when the crate is new.
        for label, table in (("lib", "[lib]"), ("bin", '[[bin]]\nname = "tool"')):
            write_crate(fresh, {"other.rs": "fn work() {}\n"}, f'\n{table}\npath = "other.rs"\n')
            assert_fail(f"new-crate-custom-{label}", run_cli(repo), "crates/fresh/other.rs [working tree] new crate root must enable")
        write_crate(fresh, {"other.rs": OPT_IN}, '\n[lib]\npath = "other.rs"\n')
        assert_pass("new-crate-custom-opted-in", run_cli(repo))

        # They stay enforced when an existing crate's root is edited.
        (fresh / "other.rs").write_text("fn work() {}\n")
        git(repo, "add", "-A")
        git(repo, "commit", "-qm", "legacy custom root")
        git(repo, "update-ref", "refs/remotes/origin/main", "HEAD")
        assert_pass("custom-root-untouched", run_cli(repo))
        (fresh / "other.rs").write_text("fn edited() {}\n")
        assert_fail("custom-root-edited", run_cli(repo), f"crates/fresh/other.rs [working tree] {ROOT_NOT_OPTED_IN}")
        git(repo, "reset", "-q", "--hard", "origin/main")

        # A new virtual workspace manifest has no package and so no roots to check.
        (repo / "examples").mkdir()
        (repo / "examples/Cargo.toml").write_text('[workspace]\nmembers = []\n')
        assert_pass("virtual-manifest", run_cli(repo))

        # The generated workspace-hack crate is exempt.
        (repo / "crates/shared/workspace-hack/src").mkdir()
        (repo / "crates/shared/workspace-hack/src/lib.rs").write_text("// generated\n")
        assert_pass("workspace-hack-exempt", run_cli(repo))


def test_clippy_opt_in_changed_file() -> None:
    with tempfile.TemporaryDirectory() as d:
        repo = Path(d)
        init_base_repo(repo)
        lib = repo / "crates/legacy/src/lib.rs"
        work = repo / "crates/legacy/src/work.rs"
        body = "fn work() { let _ = 1; }\n"
        both = "clippy::cognitive_complexity, clippy::too_many_lines"

        rejected = {
            "none": "",
            "line-comment": f"// {OPT_IN}",
            "nested-block-comment": f"/* /* */ {OPT_IN} */\n",
            "raw-string": f'const S: &str = r#"\n"{OPT_IN}"#;\n',
            "doc-string": f'#![doc = "\\"{OPT_IN}"]\n',
            "one-lint": "#![warn(clippy::too_many_lines)]\n",
            "conditional": f'#![cfg_attr(feature = "x", warn({both}))]\n',
            "outer": f"#[warn({both})]\n",
            "stringify-opt-in": f"const S: &str = stringify!({OPT_IN});\n",
            "nested-opt-in": f"#![doc = stringify!({OPT_IN})]\n",
            "macro-opt-in": f"items! {{ {OPT_IN} }}\n",
            "forbid": f"#![forbid({both})]\n",
            "nested-module": f"mod inner {{\n{OPT_IN}}}\n",
        }
        for label, header in rejected.items():
            work.write_text(header + body)
            assert_fail(label, run_cli(repo), f"crates/legacy/src/work.rs [working tree] {NOT_OPTED_IN}")

        accepted = {
            "combined": OPT_IN,
            "after-docs": f'//! Docs with "quotes" and it\'s fine.\n/* note */\n#![doc = "x]"]\n{OPT_IN}',
            "multiline": '#![warn(\n    clippy::cognitive_complexity, // why\n    clippy::too_many_lines,\n    reason = "a (b)"\n)]\n',
            "separate": "#![warn(clippy::cognitive_complexity)]\n#![warn(clippy::too_many_lines)]\n",
            "deny": f"#![deny({both})]\n",
            "raw-identifiers": "#![warn(clippy::r#cognitive_complexity, clippy::r#too_many_lines)]\n",
            "comment-in-attribute": f"#! /* why */ [warn({both})]\n",
            "comment-allow": f"{OPT_IN}// #![allow(clippy::too_many_lines)]\n/* #[allow(clippy::too_many_lines)] */\n",
            "string-allow": f'{OPT_IN}const S: &str = "#![allow(clippy::too_many_lines)]";\n',
            "raw-string-allow": f'{OPT_IN}const S: &str = r#""#![allow(clippy::too_many_lines)]"#;\n',
            "shebang": f"#!/usr/bin/env run-cargo-script\n{OPT_IN}",
            "item-expect": f'{OPT_IN}#[expect(clippy::too_many_lines, reason = "table")]\n',
        }
        for label, header in accepted.items():
            work.write_text(header + body)
            assert_pass(label, run_cli(repo))

        # Suppression fails even beside an opt-in in the file and in the crate root.
        lib.write_text(f"{OPT_IN}mod work;\n")
        work.write_text(body)
        assert_pass("crate-root-opt-in", run_cli(repo))
        suppressed = {
            "inner-allow": "#![allow(clippy::too_many_lines)]\n",
            "inner-expect": "#![expect(clippy::too_many_lines)]\n",
            "conditional-allow": "#![cfg_attr(test, allow(clippy::too_many_lines))]\n",
            "raw-identifier-allow": '#![allow(clippy::r#too_many_lines, reason="fixture")]\n',
            "assert-allow": "fn check() { assert!({ #![allow(clippy::too_many_lines)] true }); }\n",
            "stringify-inner-allow": "const S: &str = stringify!(#![allow(clippy::too_many_lines)]);\n",
            "stringify-item-allow": "const S: &str = core::stringify!(#[allow(clippy::too_many_lines)]);\n",
            "macro-rules-allow": "macro_rules! m { () => { #[allow(clippy::too_many_lines)] fn f() {} } }\n",
            "allow-after-macro": "const S: &str = stringify!(a[0] { b });\n#[allow(clippy::too_many_lines)]\n",
            "item-allow": "#[allow(clippy::too_many_lines)]\n",
        }
        for label, header in suppressed.items():
            work.write_text(OPT_IN + header + body)
            assert_fail(label, run_cli(repo), "crates/legacy/src/work.rs [working tree] suppresses clippy::too_many_lines")
        for group in ("clippy::all", "clippy::nursery", "clippy::pedantic", "warnings"):
            work.write_text(f"{OPT_IN}#![allow({group})]\n{body}")
            assert_fail(group, run_cli(repo), f"crates/legacy/src/work.rs [working tree] suppresses {group}")
        # At the start of the file, `#!` followed by a comment is still an attribute, not a shebang.
        work.write_text('#! /* comment */ [allow(clippy::too_many_lines, reason="fixture")]\n' + body)
        assert_fail("commented-allow", run_cli(repo), "crates/legacy/src/work.rs [working tree] suppresses clippy::too_many_lines")
        git(repo, "reset", "-q", "--hard", "origin/main")

        # Removing a crate root's opt-in fails on the root itself.
        (repo / "crates/demo/src/lib.rs").write_text("mod big;\n")
        assert_fail("root-opt-out", run_cli(repo), f"crates/demo/src/lib.rs [working tree] {ROOT_NOT_OPTED_IN}")
        git(repo, "reset", "-q", "--hard", "origin/main")


def test_clippy_opt_in_policy_matrix() -> None:
    """Roots opt in themselves; other files opt in themselves or inherit from a fully opted-in package."""
    code = "fn work() {}\n"
    opted = OPT_IN + code
    package = '[package]\nname = "p"\n\n[lints]\nworkspace = true\n'
    lib, main_rs, work = "src/lib.rs", "src/main.rs", "src/work.rs"
    root_fail, file_fail = ROOT_NOT_OPTED_IN, NOT_OPTED_IN
    new_fail = "new crate root must enable"
    # (label, files at the base, files edited since, expected violation per path)
    cases = [
        ("new-unopted-root", {}, {"Cargo.toml": package, lib: opted, main_rs: code}, {main_rs: new_fail}),
        ("new-opted-roots", {}, {"Cargo.toml": package, lib: opted, main_rs: opted, work: code}, {}),
        ("virtual-to-package", {"Cargo.toml": "[workspace]\n", lib: code}, {"Cargo.toml": package}, {lib: new_fail}),
        ("manifest-edit", {"Cargo.toml": package, lib: code}, {"Cargo.toml": f"{package}# note\n"}, {}),
        ("legacy-root", {"Cargo.toml": package, lib: opted, main_rs: code}, {main_rs: f"{code}\n"}, {main_rs: root_fail}),
        ("opted-root", {"Cargo.toml": package, lib: opted, main_rs: code}, {lib: f"{opted}\n"}, {}),
        ("all-roots-opted", {"Cargo.toml": package, lib: opted, main_rs: opted}, {work: code}, {}),
        ("mixed-roots", {"Cargo.toml": package, lib: opted, main_rs: code}, {work: code}, {work: file_fail}),
        ("mixed-roots-header", {"Cargo.toml": package, lib: opted, main_rs: code}, {work: opted}, {}),
        ("legacy-roots-header", {"Cargo.toml": package, lib: code, main_rs: code}, {work: opted}, {}),
        ("no-roots", {"Cargo.toml": package}, {work: code}, {work: file_fail}),
        (
            "inherited-suppression",
            {"Cargo.toml": package, lib: opted},
            {work: f"#[allow(clippy::too_many_lines)]\n{code}"},
            {work: "suppresses clippy::too_many_lines"},
        ),
        (
            "inherited-expect",
            {"Cargo.toml": package, lib: opted},
            {work: f'#[expect(clippy::too_many_lines, reason = "table")]\n{code}'},
            {},
        ),
        (
            "item-group-allow",
            {"Cargo.toml": package, lib: opted},
            {work: f"#[allow(clippy::pedantic)]\n{code}"},
            {},
        ),
        (
            "inner-allow-in-outer-attribute",
            {"Cargo.toml": package, lib: opted},
            {work: f"#[doc = stringify!(#![allow(clippy::pedantic)])]\n{code}"},
            {work: "suppresses clippy::pedantic"},
        ),
        (
            "outer-allow-in-inner-attribute",
            {"Cargo.toml": package, lib: opted},
            {work: f"#![doc = stringify!(#[allow(clippy::pedantic)])]\n{code}"},
            {},
        ),
    ]
    with tempfile.TemporaryDirectory() as d:
        repo = Path(d)
        init_base_repo(repo)

        def write(label: str, files: dict[str, str]) -> None:
            for rel, body in files.items():
                path = repo / "crates" / label / rel
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(body, encoding="utf-8")

        for label, base, _, _ in cases:
            write(label, base)
        git(repo, "add", "-A")
        git(repo, "commit", "-qm", "packages")
        git(repo, "update-ref", "refs/remotes/origin/main", "HEAD")
        for label, _, edits, _ in cases:
            write(label, edits)
        lines = run_cli(repo).stderr.splitlines()
        for label, _, _, expected in cases:
            actual = [line for line in lines if f"FAIL crates/{label}/" in line]
            assert len(actual) == len(expected), f"[{label}] expected {expected}, got {actual}"
            for rel, message in expected.items():
                needle = f"FAIL crates/{label}/{rel} [working tree] {message}"
                assert any(needle in line for line in actual), f"[{label}] missing {needle!r} in {actual}"


def test_clippy_inheritance_ignores_module_syntax() -> None:
    """How a legacy sibling root mentions a module never changes the package-wide decision."""
    siblings = [
        "",
        "mod work;",
        "mod work { mod part; }",
        '#[path = "work.rs"] mod reused;',
        'include!("work.rs");',
        "items! { mod work; }",
        "const S: &str = stringify!(mod work;);",
        "fn f() { if !{ mod work; true } {} }",
    ]
    with tempfile.TemporaryDirectory() as d:
        repo = Path(d)
        init_base_repo(repo)
        crate = repo / "crates/legacy"
        outcomes = set()
        for sibling in siblings:
            write_crate(crate, {"src/lib.rs": f"{OPT_IN}mod work;\n", "src/main.rs": f"{sibling}\n", "src/work.rs": "\n"})
            git(repo, "add", "-A")
            git(repo, "commit", "-qm", "sibling")
            git(repo, "update-ref", "refs/remotes/origin/main", "HEAD")
            (crate / "src/work.rs").write_text("fn after() {}\n")
            proc = run_cli(repo)
            outcomes.add((proc.returncode, proc.stderr.replace(git(repo, "rev-parse", "HEAD")[:12], "BASE")))
        prefix = "lint:workspace:governance:"
        message = f"{NOT_OPTED_IN}; add {OPT_IN.strip()} to this file or to crates/legacy/src/main.rs"
        expected = (
            f"{prefix} FAIL crates/legacy/src/work.rs [working tree] {message}\n"
            f"{prefix} 1 governance violation(s) found (base=BASE)\n"
        )
        assert outcomes == {(1, expected)}, f"decision depends on sibling syntax: {outcomes}"


def test_clippy_opt_in_snapshots_and_exemptions() -> None:
    with tempfile.TemporaryDirectory() as d:
        repo = Path(d)
        init_base_repo(repo)
        lib = repo / "crates/legacy/src/lib.rs"
        work = repo / "crates/legacy/src/work.rs"

        # A staged violation is not masked by a working-tree fix, nor a working-tree one by a staged fix.
        work.write_text("fn staged() {}\n")
        git(repo, "add", "-A")
        work.write_text(f"{OPT_IN}fn staged() {{}}\n")
        assert_fail("staged-masked", run_cli(repo), f"crates/legacy/src/work.rs [staged] {NOT_OPTED_IN}")
        git(repo, "add", "-A")
        assert_pass("staged-fix", run_cli(repo))
        work.write_text("fn unstaged() {}\n")
        assert_fail("wt-regression", run_cli(repo), f"crates/legacy/src/work.rs [working tree] {NOT_OPTED_IN}")
        git(repo, "reset", "-q", "--hard", "origin/main")

        # The crate root is read from the same snapshot as the file.
        work.write_text("fn staged() {}\n")
        git(repo, "add", "-A")
        lib.write_text(f"{OPT_IN}mod work;\n")
        assert_fail("unstaged-root", run_cli(repo), f"crates/legacy/src/work.rs [staged] {NOT_OPTED_IN}")
        git(repo, "add", "-A")
        assert_pass("staged-root", run_cli(repo))
        git(repo, "reset", "-q", "--hard", "origin/main")

        # Committed changes are compared with the merge base; deletions pass.
        work.write_text("fn committed() {}\n")
        git(repo, "commit", "-qam", "edit")
        assert_fail("committed", run_cli(repo), f"crates/legacy/src/work.rs {NOT_OPTED_IN}")
        git(repo, "reset", "-q", "--hard", "origin/main")
        git(repo, "rm", "-q", "crates/legacy/src/work.rs")
        assert_pass("deleted", run_cli(repo))
        git(repo, "reset", "-q", "--hard", "origin/main")

        # Files outside src/ skip the opt-in but keep the line ceiling.
        for rel in ("tests/journey.rs", "benches/speed.rs", "examples/demo.rs", "build.rs"):
            path = repo / "crates/legacy" / rel
            write_lines(path, 10)
            assert_pass(f"exempt-{rel}", run_cli(repo))
            write_lines(path, 2501)
            assert_fail(f"ceiling-{rel}", run_cli(repo), f"crates/legacy/{rel} new file exceeds 2500-line ceiling")
            path.unlink()


def test_real_repository_passes() -> None:
    assert_pass("real-repository", run_cli(SCRIPT.parents[2]))


def main() -> int:
    test_ratchet_and_snapshots()
    test_toml_manifest_cases()
    test_ci_base_and_git_failure_and_epoch()
    test_clippy_opt_in_new_crate()
    test_clippy_opt_in_changed_file()
    test_clippy_opt_in_policy_matrix()
    test_clippy_inheritance_ignores_module_syntax()
    test_clippy_opt_in_snapshots_and_exemptions()
    test_real_repository_passes()
    print("test-workspace-governance: OK (all negative-control cases passed)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
