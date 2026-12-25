"""A new developer runs the downloaded starter in a clean directory, as its README says.

Each language gets the files the console's Getting started page downloads, a
home directory whose saved Wyrd settings name another server, and a person who
signs in through ``wyrd auth login``. Every command comes from the README. Nothing is imported from this
checkout: ``test:quickstarts`` builds this commit's release artifacts, and each
language's own package manager resolves them where a published release would be.
"""

import hashlib
import json
import os
import platform
import re
import shutil
import signal
import subprocess
import sys
import time
import zipfile
from collections.abc import Callable, Iterator
from dataclasses import dataclass, field
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any
from urllib.parse import parse_qs, urlsplit

import httpx
import pytest
import tomllib
from wyrd.testing import WyrdTestServer

pytestmark = [pytest.mark.integration, pytest.mark.local_dev]

ROOT = Path(__file__).resolve().parents[4]
WHEELS = ROOT / "target/quickstarts/wheels"
"""Where ``test:quickstarts`` leaves the production wheel."""

TOOLCHAIN = ("PATH", "TMPDIR", "RUSTUP_TOOLCHAIN")
"""All a reader's terminal inherits, beside where the Rust tools live."""

SAVED_ELSEWHERE = """[client]
http_url = "http://127.0.0.1:1"
grpc_url = "http://127.0.0.1:1"
tenant = "elsewhere"
"""
"""Settings an earlier ``wyrd init`` saved. They outrank the guide's exports wherever they are read."""

FAILING = "You have a guaranteed refund."
PASSING = "I'll check your request."


@dataclass
class Starter:
    """One language's extracted starter and the terminal its reader works in."""

    directory: Path
    settings: dict[str, str] = field(repr=False)
    exports: str = ""

    def commands(self, heading: str) -> str:
        """The shell block the README publishes under ``heading``."""
        section = (self.directory / "README.md").read_text().split(f"\n## {heading}\n", 1)[1]
        return section.split("```sh\n", 1)[1].split("\n```", 1)[0]

    def run(self, heading: str) -> str:
        """Run the block under ``heading`` in the reader's terminal and return what it printed."""
        ran = subprocess.run(
            ["bash", "-ec", f"{self.exports}\n{self.commands(heading)}"],
            cwd=self.directory,
            env=self.settings,
            capture_output=True,
            text=True,
        )
        assert ran.returncode == 0, ran.stdout + ran.stderr
        return ran.stdout

    def set_up(self, approve: Callable[[str], None]) -> None:
        """Run the published install and sign-in, approving the login it opens a browser for."""
        block = self.commands("Install and sign in")
        self.exports = "\n".join(line for line in block.splitlines() if line.startswith("export "))
        # The CLI crate is not published from a commit: PATH already holds the built `wyrd`.
        block = block.replace("cargo install wyrd-cli --locked\n", "")
        with subprocess.Popen(
            ["bash", "-ec", block],
            cwd=self.directory,
            env=self.settings,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            start_new_session=True,
        ) as login:
            assert login.stdout is not None
            printed = ""
            try:
                for line in login.stdout:
                    printed += line
                    if opened := re.search(r"https?://\S*user_code=\S+", line):
                        approve(opened.group())
            except BaseException:
                # An unapproved login would wait for its code to expire.
                os.killpg(login.pid, signal.SIGKILL)
                raise
        assert login.returncode == 0, printed


def python_artifacts(work: Path) -> dict[str, str]:
    """Let uv find this commit's wheel beside PyPI."""
    return {"UV_FIND_LINKS": str(WHEELS), "UV_CACHE_DIR": str(work / "uv-cache")}


def typescript_artifacts(work: Path) -> dict[str, str]:
    """Pack this commit's SDK and addon, and have pnpm install them for ``wyrd-ai``."""
    machine = "x64" if platform.machine() == "x86_64" else "arm64"
    target = f"darwin-{machine}" if sys.platform == "darwin" else f"linux-{machine}-gnu"
    sdk = ROOT / "sdks/wyrd-sdk-ts/wyrd"
    addon = work / "addon"
    shutil.copytree(sdk.parent / f"wyrd-{target}", addon)
    shutil.copy(sdk / f"wyrd.{target}.node", addon)
    overrides = ""
    for name, package in (("wyrd-ai", sdk), (f"wyrd-ai-{target}", addon)):
        packed = subprocess.run(
            ["npm", "pack", "--silent", "--pack-destination", str(work)],
            cwd=package,
            check=True,
            capture_output=True,
            text=True,
        )
        overrides += f"  {name}: file:{work / packed.stdout.strip()}\n"
    (work / "pnpm-workspace.yaml").write_text(f"packages: [typescript]\noverrides:\n{overrides}")
    return {}


def rust_artifacts(work: Path) -> dict[str, str]:
    """Patch crates.io with this commit's crate, and put the built ``wyrd`` on PATH.

    The crate builds only with the dependency forks this workspace patches in,
    so the reader's project takes the same patches.
    """
    forks = tomllib.loads((ROOT / "Cargo.toml").read_text())["patch"]["crates-io"]
    patches = "".join(
        f"{name} = {{ {', '.join(f'{key} = {json.dumps(value)}' for key, value in fork.items())} }}\n"
        for name, fork in forks.items()
    )
    config = work / ".cargo/config.toml"
    config.parent.mkdir()
    config.write_text(
        f'[build]\ntarget-dir = "{ROOT}/target/quickstarts/rust"\n'
        f'[patch.crates-io]\nwyrd-ai = {{ path = "{ROOT}/sdks/wyrd-sdk-rust" }}\n{patches}'
    )
    (work / "bin").mkdir()
    (work / "bin/wyrd").symlink_to(ROOT / "target/debug/wyrd")
    return {"PATH": f"{work / 'bin'}:{os.environ['PATH']}"}


ARTIFACTS = {
    "python": python_artifacts,
    "typescript": typescript_artifacts,
    "rust": rust_artifacts,
}


@pytest.fixture
def server() -> Iterator[WyrdTestServer]:
    with WyrdTestServer(mutate_env=False) as running:
        yield running


def extracted(language: str, work: Path, server: WyrdTestServer) -> Starter:
    """The starter as the console downloads it, for a reader already set up for another server."""
    directory = work / language
    ignored = shutil.ignore_patterns(".venv", "node_modules", "target", "*.lock", "__pycache__")
    # Extracted files are new, so Cargo's shared target directory never reuses an edited build.
    shutil.copytree(
        ROOT / "examples/quickstarts" / language,
        directory,
        ignore=ignored,
        copy_function=shutil.copyfile,
    )
    for card in ("no-refund-promise.yaml", "support-reply.yaml"):
        shutil.copy(ROOT / "examples/setup-check" / card, directory)
    readme = directory / "README.md"
    text = readme.read_text().replace("https://wyrd.example.com", server.base_url)
    readme.write_text(text.replace("northstar", server.tenant_slug))
    settings = {name: os.environ[name] for name in TOOLCHAIN if name in os.environ}
    settings |= ARTIFACTS[language](work)
    saved = work / "home/.config/wyrd/config.toml"
    saved.parent.mkdir(parents=True, mode=0o700)
    saved.write_text(SAVED_ELSEWHERE)
    settings |= {
        "HOME": str(work / "home"),
        # Rust's tools default to the real home directory.
        "CARGO_HOME": os.environ.get("CARGO_HOME", str(Path.home() / ".cargo")),
        "RUSTUP_HOME": os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup")),
        # A cleartext test server answers gRPC on its own port.
        "WYRD_GRPC_URL": server.grpc_url,
        # The login still prints its page; this opens nothing.
        "BROWSER": "true",
    }
    return Starter(directory, settings)


def approver(server: WyrdTestServer) -> Callable[[str], None]:
    """A signed-in person who approves the device page the CLI opens."""
    _, password, _ = server.bootstrap_password_user_key(
        ["admin"], name="new-developer", ceiling=["wildcard:wildcard"]
    )

    def approve(url: str) -> None:
        page = urlsplit(url)
        # The page is on the server's public origin, which the test server reaches by its address.
        public = {"origin": f"{page.scheme}://{page.netloc}", "x-forwarded-host": page.netloc}
        with httpx.Client(base_url=server.base_url, headers=public) as browser:
            tenant = server.tenant_slug
            login = {"tenant": tenant, "username": "new-developer", "password": password}
            browser.post("/auth/browser/password/login", json=login).raise_for_status()
            user_code = parse_qs(page.query)["user_code"][0]
            decision = {"tenant": tenant, "user_code": user_code, "decision": "approve"}
            answered = browser.post("/auth/device", data=decision)
            assert answered.status_code == 200, answered.text

    return approve


def call(server: WyrdTestServer, method: str, path: str, body: object = None) -> httpx.Response:
    """Call one route of the workspace's API, the one the console reads."""
    return httpx.request(
        method,
        f"{server.base_url}/v1/tenants/{server.tenant_slug}{path}",
        headers={"x-wyrd-access-token": f"Bearer {server.access_token()}"},
        json=body,
    )


def retained(server: WyrdTestServer, execution_id: str) -> dict[str, Any]:
    """The stored result of one execution, once the server has recorded it."""
    deadline = time.monotonic() + 60
    while True:
        answered = call(server, "GET", f"/verification/executions/{execution_id}")
        if answered.is_success and answered.json().get("result"):
            return answered.json()["result"]
        assert time.monotonic() < deadline, answered.text
        time.sleep(0.5)


def hello_spans(server: WyrdTestServer) -> list[dict[str, Any]]:
    """Every ``hello`` span ``hello-wyrd`` sent from development, as Observe finds them."""
    now = datetime.now(UTC)
    body = {
        "from": (now - timedelta(hours=1)).isoformat(),
        "to": (now + timedelta(minutes=5)).isoformat(),
        "filters": {"services": ["hello-wyrd"], "environments": ["development"]},
        "limit": 50,
    }
    answered = call(server, "POST", "/observe/spans/search", body)
    assert answered.is_success, answered.text
    return [span for span in answered.json()["items"] if span["name"] == "hello"]


def fails_then_passes(
    starter: Starter,
    server: WyrdTestServer,
    heading: str,
    program: Path,
    names: tuple[str, str, str],
    version: str,
) -> None:
    """Run a verification guide, make its documented edit, and read both results back."""
    service, verifier, requirement = names
    results = []
    for verdict in ("failed", "passed"):
        printed, execution_id = starter.run(heading).split()
        assert printed == verdict
        result = retained(server, execution_id)
        assert result["outcome"]["verdict"] == verdict
        assert [each["id"] for each in result["outcome"]["requirements"]] == [requirement]
        results.append(result)
        if verdict == "failed":
            source = program.read_text()
            assert source.count(FAILING) == 1
            program.write_text(source.replace(FAILING, PASSING))
    assert results[0]["execution_id"] != results[1]["execution_id"]
    for result in results:
        for role, kind, name in (
            ("subject", "Service", service),
            ("verifier", "Verifier", verifier),
        ):
            ref = result[role]
            assert (ref["kind"], ref["name"], ref["version"]) == (kind, name, version)


@pytest.mark.parametrize("language", ARTIFACTS)
def test_starter(language: str, tmp_path: Path, server: WyrdTestServer) -> None:
    """Install, sign in, and complete all four guides with one language's published files."""
    starter = extracted(language, tmp_path, server)
    starter.set_up(approver(server))
    if language == "python":
        # PyPI may already hold this version: the guides must run this commit's build of it.
        installed = next(starter.directory.glob(".venv/lib/*/site-packages/wyrd/_wyrd*.so"))
        with zipfile.ZipFile(next(WHEELS.glob("*.whl"))) as wheel:
            built = wheel.read(f"wyrd/{installed.name}")
        assert hashlib.sha256(installed.read_bytes()).digest() == hashlib.sha256(built).digest()

    suffix = {"python": "py", "typescript": "ts", "rust": "rs"}[language]
    programs = starter.directory / ("src/bin" if language == "rust" else "")
    fails_then_passes(
        starter,
        server,
        "YAML verification",
        programs / f"verify.{suffix}",
        ("support-reply", "no-refund-promise", "no-refund-promise"),
        "1.0.0",
    )
    fails_then_passes(
        starter,
        server,
        "Native verification",
        programs / f"native.{suffix}",
        ("reply-demo", "refund-check", "no-promise"),
        # Cards written without a version get the first one from the server.
        "0.1.0",
    )

    # Registering again is safe, and each run reads back the ticket it wrote.
    tickets = []
    for registered in ("created", "already"):
        printed = starter.run("Bifrost")
        assert registered in printed.lower(), printed
        [ticket] = re.findall(r"T-[0-9a-f-]+", printed)
        assert re.search(r"resolved\W+true", printed.lower()), printed
        tickets.append(ticket)
    assert tickets[0] != tickets[1]

    assert hello_spans(server) == []
    assert "Hello, Wyrd!" in starter.run("OpenTelemetry")
    deadline = time.monotonic() + 60
    while not (spans := hello_spans(server)) and time.monotonic() < deadline:
        time.sleep(0.5)
    assert len(spans) == 1
    assert spans[0]["service_name"] == "hello-wyrd"
