"""Exercise the pre-push check through Git with a disposable destination."""

import shutil
import subprocess
from pathlib import Path

import pytest


def git(repo: Path, *args: str) -> str:
    return subprocess.check_output(["git", *args], cwd=repo, text=True).strip()


@pytest.fixture
def repo(tmp_path: Path) -> Path:
    git(tmp_path, "init", "-q")
    git(tmp_path, "init", "-q", "--bare", "destination.git")
    hook = tmp_path / ".git/hooks/pre-push"
    shutil.copyfile(Path(__file__).with_name("fork-pins.py"), hook)
    hook.chmod(0o755)
    (tmp_path / "member").mkdir()
    (tmp_path / "member/Cargo.toml").write_text('[package]\nname = "member"\n')
    (tmp_path / "Cargo.toml").write_text(
        '[workspace.dependencies]\nmember = { path = "member" }\n'
    )
    git(tmp_path, "add", "Cargo.toml", "member")
    return tmp_path


@pytest.mark.parametrize(
    ("file", "contents", "reason"),
    [
        (
            "Cargo.toml",
            '[patch.crates-io]\nx = { git = "file:///tmp/fork" }',
            "local Git source",
        ),
        (
            "Cargo.lock",
            '[[package]]\nname = "x"\nsource = "git+file:///tmp/fork#abc"',
            "local Git source",
        ),
        (
            "member/Cargo.toml",
            '[dependencies]\nx = { path = "../../fork" }',
            "path missing",
        ),
        (
            "Cargo.toml",
            '[dependencies]\nx = { git = "https://example.org/fork" }',
            "full commit SHA",
        ),
        (".cargo/config.toml", 'paths = ["../fork"]', "local Cargo path"),
        (
            "Cargo.toml",
            '[dependencies]\nx = { git = "https://127.0.0.1:0/fork", rev = "'
            + "a" * 40
            + '" }',
            "Cannot fetch",
        ),
    ],
)
def test_push_rejects_invalid_source_on_second_ref(
    repo: Path, file: str, contents: str, reason: str
) -> None:
    good = git(repo, "write-tree")
    (repo / file).parent.mkdir(exist_ok=True)
    (repo / file).write_text(contents)
    git(repo, "add", file)
    bad = git(repo, "write-tree")
    git(repo, "read-tree", "--reset", "-u", good)

    push = subprocess.run(
        ["git", "push", "destination.git", f"{good}:refs/tags/a", f"{bad}:refs/tags/b"],
        cwd=repo,
        capture_output=True,
        check=False,
        text=True,
    )
    assert push.returncode != 0
    assert reason in push.stderr
    assert not git(repo, "ls-remote", "destination.git")


def test_push_uses_committed_paths_and_allows_deletion(repo: Path) -> None:
    tree = git(repo, "write-tree")
    (repo / "Cargo.toml").write_text('[dependencies]\nx = { path = "../fork" }')
    git(repo, "push", "destination.git", f"{tree}:refs/tags/good")
    assert git(repo, "ls-remote", "destination.git") == f"{tree}\trefs/tags/good"
    git(repo, "push", "destination.git", ":refs/tags/good")
    assert not git(repo, "ls-remote", "destination.git")
