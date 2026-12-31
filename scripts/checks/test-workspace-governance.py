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
        assert_fail("custom-root-edited", run_cli(repo), f"crates/fresh/other.rs [working tree] {NOT_OPTED_IN}")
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
            "stringify-inner-allow": f"{OPT_IN}const S: &str = stringify!(#![allow(clippy::too_many_lines)]);\n",
            "stringify-item-allow": f"{OPT_IN}const S: &str = core::stringify!(#[allow(clippy::too_many_lines)]);\n",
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
            "inner-group-allow": "#![allow(clippy::pedantic)]\n",
            "inner-expect": "#![expect(clippy::too_many_lines)]\n",
            "conditional-allow": "#![cfg_attr(test, allow(clippy::too_many_lines))]\n",
            "raw-identifier-allow": '#![allow(clippy::r#too_many_lines, reason="fixture")]\n',
            "macro-body-allow": "fn check() { assert!({ #![allow(clippy::too_many_lines)] true }); }\n",
            "allow-after-macro": "const S: &str = stringify!(a[0] { b });\n#[allow(clippy::too_many_lines)]\n",
            "item-allow": "#[allow(clippy::too_many_lines)]\n",
        }
        for label, header in suppressed.items():
            work.write_text(OPT_IN + header + body)
            assert_fail(label, run_cli(repo), "crates/legacy/src/work.rs [working tree] suppresses clippy::too_many_lines")
        # At the start of the file, `#!` followed by a comment is still an attribute, not a shebang.
        work.write_text('#! /* comment */ [allow(clippy::too_many_lines, reason="fixture")]\n' + body)
        assert_fail("commented-allow", run_cli(repo), "crates/legacy/src/work.rs [working tree] suppresses clippy::too_many_lines")
        git(repo, "reset", "-q", "--hard", "origin/main")

        # Removing a crate root's opt-in fails on the root itself.
        (repo / "crates/demo/src/lib.rs").write_text("mod big;\n")
        assert_fail("root-opt-out", run_cli(repo), f"crates/demo/src/lib.rs [working tree] {NOT_OPTED_IN}")
        git(repo, "reset", "-q", "--hard", "origin/main")

        # A module answers to the root that declares it, not to any opted-in sibling root.
        lib.write_text(f"{OPT_IN}mod work;\n")
        main_rs = repo / "crates/legacy/src/main.rs"
        main_rs.write_text("mod cli;\nmod work {}\nfn main() {}\n")
        git(repo, "add", "-A")
        git(repo, "commit", "-qm", "opted-in lib beside legacy bin")
        git(repo, "update-ref", "refs/remotes/origin/main", "HEAD")
        work.write_text(body)
        assert_pass("lib-module", run_cli(repo))
        (repo / "crates/legacy/src/cli.rs").write_text(body)
        assert_fail("bin-module", run_cli(repo), f"crates/legacy/src/cli.rs [working tree] {NOT_OPTED_IN}")
        (repo / "crates/legacy/src/cli.rs").unlink()


def test_clippy_opt_in_module_tree() -> None:
    """A changed file answers to exactly the roots whose module trees compile it.

    Each crate's opted-in lib compiles the target directly, so only the legacy bin's own tree can flag it.
    """
    # (label, legacy bin, intermediate files, changed file, whether the bin compiles it)
    cases = [
        ("path-reuse", '#[path = "work.rs"] mod reused;', {}, "work.rs", True),
        ("unrelated-inline", "mod work {}", {}, "work/part.rs", False),
        ("inline-child", "mod work { mod part; }", {}, "work/part.rs", True),
        ("sibling-of-inline", "mod work { fn f() {} } mod part;", {}, "part.rs", True),
        ("path-in-inline", 'mod work { #[path = "odd.rs"] mod part; }', {}, "work/odd.rs", True),
        ("path-on-inline", '#[path = "odd"] mod work { mod part; }', {}, "odd/part.rs", True),
        ("conditional-path", '#[cfg_attr(unix, path = "a.rs")] mod b;', {}, "a.rs", True),
        ("conditional-inline", '#[cfg_attr(all(), path = "work")] mod reused { mod part; }', {}, "work/part.rs", True),
        ("conditional-inline-default", '#[cfg_attr(any(), path = "x")] mod work { mod part; }', {}, "work/part.rs", True),
        ("nested-file", "mod a;", {"a.rs": "mod b;"}, "a/b.rs", True),
        ("mod-rs", "mod a;", {"a/mod.rs": "mod b;"}, "a/b.rs", True),
        ("path-from-nested", "mod a;", {"a.rs": '#[path = "b.rs"] mod c;'}, "b.rs", True),
        ("path-child-dir", '#[path = "x/a.rs"] mod a;', {"x/a.rs": "mod b;"}, "x/b.rs", True),
        ("include", 'include!("a.rs");', {}, "a.rs", True),
        ("raw-identifier", "mod r#type;", {}, "type.rs", True),
        ("escaped-path", r'#[path = "\x61\u{6_2}.rs"] mod c;', {}, "ab.rs", True),
        ("escaped-include", r'include!("\u{61}.rs");', {}, "a.rs", True),
        ("escaped-quote", r'#[path = "a\"b.rs"] mod c;', {}, 'a"b.rs', True),
        ("line-continuation", '#[path = "a\\\n    b.rs"] mod c;', {}, "ab.rs", True),
        ("raw-path", '#[path = r#"a.rs"#] mod c;', {}, "a.rs", True),
        ("raw-path-keeps-escapes", r'#[path = r"\x61.rs"] mod c;', {}, "a.rs", False),
        ("commented", '// mod a;\nconst S: &str = "mod a;";', {}, "a.rs", False),
        ("stringify-parens", "const S: &str = stringify!(mod a;);", {}, "a.rs", False),
        ("stringify-brackets", "const S: &str = std::stringify![{ x } mod a;];", {}, "a.rs", False),
        ("forwarding-macro", "items! { mod work; }", {}, "work.rs", True),
        ("forwarding-macro-path", 'items!(#[path = "work.rs"] mod reused;);', {}, "work.rs", True),
        ("macro-rules", "macro_rules! wrap { () => { mod a; } }", {}, "a.rs", False),
        ("after-macro", "const S: &str = stringify!(mod b;); mod a;", {}, "a.rs", True),
    ]
    with tempfile.TemporaryDirectory() as d:
        repo = Path(d)
        init_base_repo(repo)
        sources = [repo / f"crates/tree{index}/src" for index in range(len(cases))]
        for src, (_, main_rs, between, target, _) in zip(sources, cases, strict=True):
            lib = f"{OPT_IN}#[path = r#\"{target}\"#] mod covered;\n"
            files = {"lib.rs": lib, "main.rs": main_rs, **between, target: "fn before() {}\n"}
            write_crate(src.parent, {f"src/{rel}": body for rel, body in files.items()})
        git(repo, "add", "-A")
        git(repo, "commit", "-qm", "module trees")
        git(repo, "update-ref", "refs/remotes/origin/main", "HEAD")

        def flagged_labels() -> set[str]:
            out = run_cli(repo).stderr
            return {
                label
                for src, (label, _, _, target, _) in zip(sources, cases, strict=True)
                if f"{(src / target).relative_to(repo)} [working tree] {NOT_OPTED_IN}" in out
            }

        for src, (_, _, _, target, _) in zip(sources, cases, strict=True):
            (src / target).write_text("fn after() {}\n")
        expected = {label for label, _, _, _, compiled in cases if compiled}
        assert flagged_labels() == expected, f"wrong owners: {sorted(flagged_labels() ^ expected)}"

        # Dropping the bin's declaration leaves only the opted-in lib, so every target passes.
        for src in sources:
            (src / "main.rs").write_text("fn main() {}\n")
        assert not flagged_labels(), f"still flagged without a bin declaration: {sorted(flagged_labels())}"

        # A file no module tree reaches answers to every root of its crate.
        git(repo, "reset", "-q", "--hard", "origin/main")
        orphan = sources[0] / "orphan.rs"
        orphan.write_text("fn after() {}\n")
        assert_fail("orphan", run_cli(repo), f"{orphan.relative_to(repo)} [working tree] {NOT_OPTED_IN}")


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
    test_clippy_opt_in_module_tree()
    test_clippy_opt_in_snapshots_and_exemptions()
    test_real_repository_passes()
    print("test-workspace-governance: OK (all negative-control cases passed)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
