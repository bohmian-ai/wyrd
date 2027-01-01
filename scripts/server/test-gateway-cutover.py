"""Upgrade a two-replica deployment from one pinned server build to another, with downtime.

``build`` preserves the server each commit's ``build:server`` produces. ``run``
starts the older build beside a controlled supplier, closes traffic, stops every
older replica, and only then migrates and starts the newer build, checks its
administration, and restores traffic. It then rolls back the same way, first
showing that the older build alone reads what the newer one stored. Both builds
serve one tenant on one PostgreSQL. Every step is recorded, and a missing
or altered build, a surviving older replica, or a call while traffic is closed
fails the lane.

``--enabled`` names the built-in adapters the newer build must accept and serve.
Every other new identity must be refused by both builds.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import tempfile
import threading
import time
from collections.abc import Callable
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from mmap import ACCESS_READ, mmap
from pathlib import Path
from typing import Any, ClassVar, NamedTuple
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[2]
BUILDS = ROOT / "target" / "cutover"
"""One directory per commit, holding its server and the record of its build."""
SOURCES = BUILDS / "source"
"""One temporary checkout per commit being built."""
COMPILED_IN = re.compile(rb"/target/cutover/source/([0-9a-f]{40})(?![0-9a-f])")
"""A checkout under ``SOURCES`` as the compiler writes it into an executable."""

NEW_ADAPTERS = ("deepseek", "grok", "mistral", "meta")
"""Built-in adapters whose credentials carry a ``builtin:`` identity."""


class Served(NamedTuple):
    """How traffic calls one adapter a release enables."""

    model: str
    """The model called."""
    route: str
    """The gateway and supplier operation, below each one's base."""
    base: str
    """Path of the supplier's base URL."""


SERVED = {
    "deepseek": Served("deepseek-flash", "chat/completions", ""),
    "grok": Served("grok-4.7", "responses", "/v1"),
    "mistral": Served("mistral-large-4-0", "chat/completions", "/v1"),
    "meta": Served("muse-spark-1.3", "chat/completions", "/v1"),
}
"""Every adapter a release may enable."""

INVALID = "WYRD_GATEWAY_400_INVALID_CONFIGURATION"
CLOSED_FIELDS = ("provider", "adapter", "deployments[1].adapter")
"""Field a build that reads an adapter names when refusing it as a credential, a deployment, and both."""
TENANT = "cutover"
KEYS = {"openai/gpt-4o": "sk-openai", "own/deepseek-chat": "sk-own-deepseek"}
"""The supplier key of each model traffic always calls. ``own`` is the tenant's own provider ``deepseek``."""


def git(*args: str, cwd: Path = ROOT) -> str:
    """The output of one git command."""
    done = subprocess.run(["git", *args], cwd=cwd, check=True, stdout=subprocess.PIPE, text=True)
    return done.stdout.strip()


def commit(revision: str) -> str:
    """The full commit ``revision`` names."""
    return git("rev-parse", "--verify", f"{revision}^{{commit}}")


def digest(path: Path) -> str:
    """SHA-256 of a file."""
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def compiled_from(server: Path) -> set[str]:
    """The commits whose checkouts the compiler recorded inside ``server``.

    Every build runs in a checkout named after its commit, and the debug
    information of each workspace crate holds the directory it was compiled in.
    The executable therefore names its own source, whatever is recorded beside it.
    """
    with server.open("rb") as file, mmap(file.fileno(), 0, access=ACCESS_READ) as content:
        return {found.group(1).decode() for found in COMPILED_IN.finditer(content)}


def preserved(sha: str, builds: Path = BUILDS) -> tuple[Path, dict[str, Any]]:
    """The server preserved for commit ``sha`` and the record of its build.

    Raises:
        SystemExit: when it was never built, is not the file that was, or was
            compiled from anything but ``sha``.
    """
    server, record = builds / sha / "wyrd-server", builds / sha / "build.json"
    if not server.is_file() or not record.is_file():
        raise SystemExit(f"no server is preserved for {sha}")
    built = json.loads(record.read_text())
    if built["commit"] != sha or built["sha256"] != digest(server):
        raise SystemExit(f"the server preserved for {sha} is not the one built from it")
    if (sources := compiled_from(server)) != {sha}:
        raise SystemExit(f"the server preserved for {sha} was compiled from {sorted(sources)}")
    return server, built


def pinned(source: Path, sha: str) -> bool:
    """Whether ``source`` is a clean checkout of exactly ``sha``."""
    state = git("rev-parse", "HEAD", cwd=source), git("status", "--porcelain", cwd=source)
    return state == (sha, "")


def build_from(source: Path, sha: str) -> None:
    """Build the server in ``source``, a clean checkout of ``sha``, and preserve it."""
    subprocess.run(["mise", "run", "build:server"], cwd=source, check=True)
    if not pinned(source, sha):
        raise SystemExit(f"{source} did not stay a clean checkout of {sha}")
    target = Path(os.environ.get("CARGO_TARGET_DIR", "target"))
    # The directory appears whole, so a partial copy is never taken for a build.
    staged = BUILDS / f"{sha}.partial"
    shutil.rmtree(staged, ignore_errors=True)
    staged.mkdir(parents=True)
    server = staged / "wyrd-server"
    shutil.copy2(source / target / "debug" / "wyrd-server", server)
    version = subprocess.run(
        [server, "--version"], check=True, stdout=subprocess.PIPE, text=True
    ).stdout.strip()
    built = {"commit": sha, "sha256": digest(server), "version": version}
    (staged / "build.json").write_text(json.dumps(built))
    staged.rename(BUILDS / sha)


def build(shas: list[str]) -> None:
    """Preserve the server of every commit in ``shas`` that has none.

    Each is built in a worktree of its own named after the commit, which is what
    lets the executable prove its source and never moves the current checkout.
    """
    for sha in shas:
        if not (BUILDS / sha).exists():
            source = SOURCES / sha
            git("worktree", "add", "--detach", str(source), sha)
            try:
                build_from(source, sha)
            finally:
                git("worktree", "remove", "--force", str(source))
        preserved(sha)


def refused(check: Callable[[], object], why: str) -> None:
    """Fail unless ``check`` stops the lane for ``why``."""
    try:
        check()
    except (AssertionError, SystemExit) as stopped:
        assert why in str(stopped), stopped
    else:
        raise AssertionError(f"a check passed that must stop the lane: {why}")


def wrong_builds_are_refused(old: str, new: str) -> None:
    """Show that a missing, altered, mislabelled or swapped build stops the lane.

    The swaps use the two real servers, each recorded with a matching digest as
    the build of the other's commit, so only the executable itself can tell.
    """
    with tempfile.TemporaryDirectory() as root:
        builds = Path(root)

        def record(sha: str, commit: str, server: Path) -> None:
            built = {"commit": commit, "sha256": digest(server)}
            (builds / sha / "build.json").write_text(json.dumps(built))

        refused(lambda: preserved(old, builds), "no server is preserved")
        for sha, other in ((old, new), (new, old)):
            (builds / sha).mkdir()
            server = builds / sha / "wyrd-server"
            server.symlink_to(BUILDS / other / "wyrd-server")
            record(sha, sha, server)
            refused(
                lambda sha=sha, other=other: preserved(sha, builds), f"compiled from ['{other}']"
            )
            record(sha, other, server)
            refused(lambda sha=sha: preserved(sha, builds), "is not the one built from it")
            server.unlink()
            server.write_text("altered")
            refused(lambda sha=sha: preserved(sha, builds), "is not the one built from it")
            record(sha, sha, server)
            refused(lambda sha=sha: preserved(sha, builds), "compiled from []")
    note("wrong builds refused", cases=["missing", "swapped", "mislabelled", "altered", "unproven"])


RECORD: list[dict[str, Any]] = []


def note(event: str, **facts: Any) -> None:
    """Record one step and print it."""
    RECORD.append({"at": round(time.time(), 3), "event": event, **facts})
    print(json.dumps(RECORD[-1]), flush=True)


class Supplier(BaseHTTPRequestHandler):
    """The one supplier both builds call: answers every chat and response and remembers who asked."""

    seen: ClassVar[list[tuple[str, str, str]]] = []
    """Path, model and bearer of every delivery, in arrival order."""
    arrived: ClassVar[threading.Event] = threading.Event()
    """Set once the held call was delivered."""
    release: ClassVar[threading.Event] = threading.Event()
    """Lets the held call be answered."""

    def do_POST(self) -> None:
        """Answer one call, first waiting for release when a chat asks to ``hold``.

        A response is answered only when it declines storage and bounds its output.
        """
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        self.seen.append((self.path, body["model"], self.headers.get("authorization", "")))
        if self.path.endswith("/responses"):
            declined = body.get("store") is False and body.get("max_output_tokens") == 16
            self.answer(200 if declined else 400, response(body["model"]))
            return
        if body["messages"][0]["content"] == "hold":
            self.arrived.set()
            self.release.wait(30)
        message = {"role": "assistant", "content": "ok"}
        completion = {
            "id": "c",
            "object": "chat.completion",
            "created": 1,
            "model": body["model"],
            "choices": [{"index": 0, "finish_reason": "stop", "message": message}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
        }
        self.answer(200, completion)

    def answer(self, status: int, body: dict[str, Any]) -> None:
        """Send ``body`` as JSON."""
        payload = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, format: str, *args: Any) -> None:
        """Keep the record free of access lines."""


def response(model: str) -> dict[str, Any]:
    """A completed Responses answer of ``model``."""
    return {
        "id": "r",
        "object": "response",
        "created_at": 1,
        "model": model,
        "status": "completed",
        "output": [],
        "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2},
    }


def request(
    url: str,
    *,
    method: str = "GET",
    headers: dict[str, str] | None = None,
    body: bytes | None = None,
) -> tuple[int, str]:
    """Status and text of one HTTP request, refusals included."""
    sent = Request(url, data=body, headers=headers or {}, method=method)
    try:
        with urlopen(sent, timeout=60) as answer:
            return answer.status, answer.read().decode()
    except HTTPError as refusal:
        with refusal:
            return refusal.code, refusal.read().decode()


def free_port() -> int:
    """A loopback port nothing listens on."""
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


@dataclass
class Replica:
    """One server process of a pinned build."""

    name: str
    sha: str
    home: Path
    port: int = field(default_factory=free_port)
    process: subprocess.Popen[bytes] = field(init=False)
    launched: ClassVar[list[subprocess.Popen[bytes]]] = []
    """Every server process this run started, so a failed run leaves none behind."""

    def __post_init__(self) -> None:
        """Start serving over the deployment's shared database, keys, and storage."""
        data = self.home / self.name
        data.mkdir()
        ports = {
            "WYRD_SERVER_BIND": self.port,
            "WYRD_GRPC_BIND": free_port(),
            "WYRD_BIFROST_PEER_BIND_ADDR": free_port(),
            "WYRD_METRICS_BIND": free_port(),
        }
        env = {
            **server_env(self.home),
            **{name: f"127.0.0.1:{port}" for name, port in ports.items()},
            "WYRD_PUBLIC_URL": self.url,
            "WYRD_BIFROST_DATA_DIR": str(data / "bifrost"),
        }
        with (data / "server.log").open("wb") as log:
            self.process = subprocess.Popen(
                [preserved(self.sha)[0]], cwd=data, env=env, stdout=log, stderr=log
            )
        self.launched.append(self.process)

    @property
    def url(self) -> str:
        """Where the replica serves."""
        return f"http://127.0.0.1:{self.port}"

    def ready(self) -> None:
        """Wait until the replica serves."""
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline and self.process.poll() is None:
            try:
                if request(f"{self.url}/readyz")[0] == 200:
                    return
            except OSError:
                pass
            time.sleep(0.1)
        log = (self.home / self.name / "server.log").read_text(errors="replace")
        raise AssertionError(f"{self.name} never served:\n{log[-4000:]}")

    def listening(self) -> bool:
        """Whether anything still accepts connections on the replica's port."""
        with socket.socket() as probe:
            return probe.connect_ex(("127.0.0.1", self.port)) == 0

    def admin(
        self, token: str, route: str, *, method: str = "GET", body: Any = None
    ) -> tuple[int, str]:
        """One gateway administration request as the tenant's administrator."""
        return request(
            f"{self.url}/v1/tenants/{TENANT}/admin/gateway/{route}",
            method=method,
            headers={
                "x-wyrd-access-token": f"Bearer {token}",
                "content-type": "application/json",
            },
            body=None if body is None else json.dumps(body).encode(),
        )


def server_env(home: Path) -> dict[str, str]:
    """The settings every process of the deployment shares, and nothing the caller set."""
    inherited = (
        "PATH",
        "WYRD_DATABASE_URL",
        "WYRD_PLATFORM_DATABASE_URL",
        "WYRD_DB_MAX_CONNECTIONS",
        "WYRD_DB_MAX_CONNECTIONS_VALA",
    )
    return {
        **{name: os.environ[name] for name in inherited},
        "HOME": str(home),
        "APP_ENV": "development",
        "WYRD_CONFIG_PATH": str(home / "server.toml"),
        "WYRD_SIGNING_KEY_FILE": str(home / "signing.pem"),
        "WYRD_KMS_BACKEND": "file",
        "WYRD_KMS_KEY_DIR": str(home / "kms"),
        "WYRD_KMS_ACTIVE_KEY": "v1",
        "WYRD_STORAGE_URL": f"file://{home / 'storage'}",
        "WYRD_VERIFICATION_MONTY_MEMORY_MIB": "16",
    }


def start(label: str, sha: str, home: Path) -> list[Replica]:
    """Start both replicas of build ``sha`` and wait until each serves."""
    replicas = [Replica(f"{label}-{index}", sha, home) for index in range(2)]
    for replica in replicas:
        replica.ready()
    note(
        "started",
        build=sha,
        version=preserved(sha)[1],
        replicas={replica.name: replica.process.pid for replica in replicas},
    )
    return replicas


def sessions() -> int:
    """Database sessions any Wyrd server process still holds."""
    query = (
        "SELECT count(*) FROM pg_stat_activity WHERE usename IN ('wyrd_tenant', 'wyrd_platform')"
    )
    compose = ["docker", "compose", "--project-name", os.environ["WYRD_TEST_POSTGRES_PROJECT"]]
    psql = ["psql", "--username=wyrd_test_admin", "--dbname=wyrd", "-Atc", query]
    done = subprocess.run(
        [*compose, "exec", "-T", "postgres", *psql],
        cwd=ROOT,
        check=True,
        stdout=subprocess.PIPE,
        text=True,
    )
    return int(done.stdout)


def none_remain(replicas: list[Replica]) -> None:
    """Fail while any of ``replicas`` runs, listens, or holds a database session."""
    for replica in replicas:
        assert replica.process.poll() is not None, f"{replica.name} is still running"
        assert not replica.listening(), f"{replica.name} still accepts connections"
    deadline = time.monotonic() + 10
    while (held := sessions()) and time.monotonic() < deadline:
        time.sleep(0.2)
    assert held == 0, f"{held} database sessions remain open"
    note("none remain", replicas=[replica.name for replica in replicas], database_sessions=held)


def route_of(address: str) -> str:
    """The operation ``address`` is called on; the models always called are chats."""
    served = SERVED.get(address.partition("/")[0])
    return served.route if served else "chat/completions"


def supplier_path(address: str) -> str:
    """The supplier path a call of ``address`` must arrive at."""
    served = SERVED.get(address.partition("/")[0])
    return f"{served.base if served else '/v1'}/{route_of(address)}"


@dataclass
class Traffic:
    """The application calls of the tenant, sent to every replica in turn while open."""

    key: str
    models: dict[str, str] = field(default_factory=lambda: KEYS)
    """The supplier key of each model called; changed only while traffic is closed."""
    replicas: list[Replica] = field(default_factory=list)
    answered: dict[str, int] = field(default_factory=dict)
    failures: list[str] = field(default_factory=list)
    closed: threading.Event = field(default_factory=threading.Event)
    sender: threading.Thread | None = None
    delivered: int = 0
    """Deliveries the supplier had received when traffic last closed."""

    def call(self, replica: Replica, model: str, content: str = "hi") -> tuple[int, str]:
        """One call of ``model`` through ``replica``, on the operation it is served on."""
        route = route_of(model)
        if route == "responses":
            body = {"model": model, "max_output_tokens": 16, "store": False, "input": content}
        else:
            messages = [{"role": "user", "content": content}]
            body = {"model": model, "max_completion_tokens": 16, "messages": messages}
        return request(
            f"{replica.url}/v1/{route}",
            method="POST",
            headers={"authorization": f"Bearer {self.key}", "content-type": "application/json"},
            body=json.dumps(body).encode(),
        )

    def _send(self) -> None:
        while not self.closed.is_set():
            for replica in self.replicas:
                for model in self.models:
                    try:
                        status, text = self.call(replica, model)
                    except OSError as lost:
                        status, text = 0, str(lost)
                    if status == 200:
                        self.answered[replica.name] = self.answered.get(replica.name, 0) + 1
                    else:
                        self.failures.append(f"{replica.name} {model}: {status} {text}")
            time.sleep(0.02)

    def warm(self, replica: Replica) -> int:
        """Call ``replica`` until it has loaded the tenant, returning how often it asked for a retry.

        A server refuses a tenant's first calls with a retryable 503 while it loads
        the tenant. Any other refusal, or one lasting ten seconds, fails.
        """
        deadline, retries = time.monotonic() + 10, 0
        while (answer := self.call(replica, "openai/gpt-4o"))[0] != 200:
            assert "WYRD_SERVER_503_SERVICE_UNAVAILABLE" in answer[1], answer
            assert time.monotonic() < deadline, f"{replica.name} never loaded the tenant"
            retries += 1
            time.sleep(0.05)
        return retries

    def open(self, replicas: list[Replica]) -> None:
        """Warm ``replicas``, then send calls until each has answered several of every model.

        Once a replica is warm, every call it does not answer fails the lane.
        """
        self.replicas, self.answered = replicas, {}
        before = len(Supplier.seen)
        retries = {replica.name: self.warm(replica) for replica in replicas}
        self.closed.clear()
        self.sender = threading.Thread(target=self._send, daemon=True)
        self.sender.start()
        deadline = time.monotonic() + 30
        while any(self.answered.get(replica.name, 0) < 6 for replica in replicas):
            assert not self.failures, self.failures[0]
            assert time.monotonic() < deadline, f"calls went unanswered: {self.answered}"
            time.sleep(0.05)
        expected = {
            (supplier_path(name), name.partition("/")[2], f"Bearer {key}")
            for name, key in self.models.items()
        }
        assert set(Supplier.seen[before:]) == expected, "a supplier key moved to another model"
        note("traffic open", retries_while_loading=retries)

    def close(self) -> None:
        """Stop sending and wait for every call already sent."""
        self.closed.set()
        assert self.sender
        self.sender.join(60)
        assert not self.sender.is_alive(), "a call is still in flight"
        assert not self.failures, self.failures[0]
        self.delivered = len(Supplier.seen)
        note("traffic closed", answered=self.answered, delivered=self.delivered)

    def still_closed(self) -> None:
        """Fail if the supplier heard anything since traffic closed."""
        assert len(Supplier.seen) == self.delivered, "the supplier was called while traffic closed"
        note("no traffic", delivered=self.delivered)


def drain(replicas: list[Replica], traffic: Traffic) -> None:
    """Close traffic and let the last open call finish while every replica still runs.

    A stopping server cancels the gateway calls it still holds, so an operator who
    stops one before this loses them.
    """
    Supplier.arrived.clear()
    Supplier.release.clear()
    held: list[tuple[int, str]] = []
    caller = threading.Thread(
        target=lambda: held.append(traffic.call(replicas[0], "openai/gpt-4o", "hold"))
    )
    caller.start()
    assert Supplier.arrived.wait(30), "the held call never reached the supplier"
    traffic.close()
    assert caller.is_alive(), "the held call ended before it was released"
    Supplier.release.set()
    caller.join(60)
    assert held and held[0][0] == 200, f"the last open call was lost: {held}"
    note("drained", last_call=held[0][0])


def stop(replicas: list[Replica], traffic: Traffic) -> None:
    """Stop every drained replica and require that nothing of it remains."""
    traffic.still_closed()
    exits = {}
    for replica in replicas:
        # One replica left is the state an upgrade must not start from.
        refused(lambda: none_remain(replicas), "is still running")
        replica.process.send_signal(signal.SIGTERM)
        exits[replica.name] = replica.process.wait(60)
    assert set(exits.values()) == {0}, f"a replica did not stop cleanly: {exits}"
    note("stopped", exits=exits)
    none_remain(replicas)


def withdraw(replicas: list[Replica], token: str, enabled: list[str], traffic: Traffic) -> None:
    """Remove the configuration only the newer build reads, once its traffic has drained.

    Each deployment goes before the credential it names. Every replica must then
    read only ordinary configuration, which is all the older build can load.
    """
    traffic.still_closed()
    for adapter in enabled:
        for route in (f"provider-deployments/{adapter}", f"provider-credentials/{adapter}-key"):
            status, text = replicas[0].admin(token, route, method="DELETE")
            assert status in (200, 204), f"{route} was not removed: {status} {text}"
    for replica in replicas:
        left = inventory(replica, token)
        names = {kind: {row["name"] for row in rows} for kind, rows in left.items()}
        assert names == {
            "provider-credentials": {"openai-key", "own-key"},
            "provider-deployments": {"openai", "own"},
        }, f"{replica.name} still reads {names}"
    note("new configuration removed", adapters=enabled)


def read_alone(sha: str, home: Path, key: str, written: dict[str, Any], traffic: Traffic) -> None:
    """Show that the older build, alone and without traffic, reads what the newer one stored.

    It must list the same configuration and load the tenant, offering none of the
    models only the newer build serves.
    """
    readers = start("reader", sha, home)
    for replica in readers:
        left = inventory(replica, access_token(replica, key))
        assert left == written, f"{replica.name} reads other configuration: {left}"
        headers = {"authorization": f"Bearer {key}"}
        deadline = time.monotonic() + 10
        while (answer := request(f"{replica.url}/v1/models", headers=headers))[0] == 503:
            assert time.monotonic() < deadline, f"{replica.name} never loaded the tenant"
            time.sleep(0.05)
        assert answer[0] == 200, f"{replica.name} cannot load the tenant: {answer}"
        offered = {model["id"] for model in json.loads(answer[1])["data"]}
        new = {f"{adapter}/{served.model}" for adapter, served in SERVED.items()}
        assert not offered & new, f"{replica.name} offers {offered}"
    note("older build read alone", read=written)
    stop(readers, traffic)


def credential(name: str, provider: str, secret: str) -> dict[str, Any]:
    """A credential document submitting ``secret``."""
    return {"name": name, "provider": provider, "source": {"managed_secret": {"secret": secret}}}


def deployment(name: str, adapter: Any, key: str) -> dict[str, Any]:
    """A deployment document sending the credential ``key`` as a bearer."""
    return {"name": name, "adapter": adapter, "auth": {"bearer": {"credential": key}}}


def inventory(replica: Replica, token: str) -> dict[str, Any]:
    """The tenant's stored credentials and deployments, as ``replica`` reads them."""
    read = {}
    for kind in ("provider-credentials", "provider-deployments"):
        status, text = replica.admin(token, kind)
        assert status == 200, f"{replica.name} cannot read {kind}: {text}"
        assert "sk-" not in text, f"{replica.name} disclosed a supplier key"
        read[kind] = json.loads(text)
    return read


def refuses(replica: Replica, token: str, adapter: str) -> list[tuple[str, str | None]]:
    """Submit ``adapter`` by every write route, requiring a refusal that stores nothing.

    Returns each refusal's code and the field it names.
    """
    before = inventory(replica, token)
    key = credential(f"new-{adapter}-key", f"builtin:{adapter}", "sk-new")
    # No stored credential can match the adapter, so only the field the refusal
    # names tells a closed adapter from a mismatched credential.
    target = deployment(f"new-{adapter}", adapter, "openai-key")
    ordinary = credential("beside-key", "openai", "sk-beside")
    writes = [
        ("PUT", f"provider-credentials/{key['name']}", key),
        ("PUT", f"provider-deployments/{target['name']}", target),
        (
            "POST",
            "provider-deployments",
            {
                "credentials": [ordinary, key],
                "deployments": [
                    deployment("beside", "openai", ordinary["name"]),
                    deployment(target["name"], adapter, key["name"]),
                ],
            },
        ),
    ]
    refusals = []
    for method, route, body in writes:
        status, text = replica.admin(token, route, method=method, body=body)
        assert 400 <= status < 500, f"{replica.name} accepted {adapter} at {route}: {status} {text}"
        assert "sk-" not in text, f"{replica.name} disclosed a supplier key"
        refusal = json.loads(text)
        refusals.append((refusal["code"], (refusal.get("details") or {}).get("field")))
    assert inventory(replica, token) == before, f"refusing {adapter} changed the tenant"
    return refusals


def administer(
    replicas: list[Replica], token: str, supplier: str, enabled: list[str], *, reads: bool
) -> None:
    """Write through the first replica and read back through both.

    Every ordinary write must succeed, as must one of each ``enabled`` adapter.
    Every other new adapter must be refused, by name when the build ``reads`` it.
    """
    first = replicas[0]
    writes = {
        "provider-credentials/openai-key": credential("openai-key", "openai", "sk-openai"),
        "provider-credentials/own-key": credential("own-key", "deepseek", "sk-own-deepseek"),
        "provider-deployments/openai": deployment("openai", "openai", "openai-key"),
        "provider-deployments/own": deployment(
            "own", {"openai_compatible": {"base_url": f"{supplier}/v1"}}, "own-key"
        ),
        "capture-policy": {"mode": "metadata", "payload_fields": []},
    }
    for route, body in writes.items():
        status, text = first.admin(token, route, method="PUT", body=body)
        assert status == 200, f"{first.name} refused {route}: {status} {text}"
    for adapter in enabled:
        key = credential(f"{adapter}-key", f"builtin:{adapter}", f"sk-{adapter}")
        target = {**deployment(adapter, adapter, key["name"]), "models": [SERVED[adapter].model]}
        body = {"credentials": [key], "deployments": [target]}
        status, text = first.admin(token, "provider-deployments", method="POST", body=body)
        assert status == 200, f"{first.name} refused {adapter}: {status} {text}"
    refusals = {
        adapter: refuses(first, token, adapter)
        for adapter in NEW_ADAPTERS
        if adapter not in enabled
    }
    if reads:
        closed = [(INVALID, field) for field in CLOSED_FIELDS]
        assert all(refusal == closed for refusal in refusals.values()), refusals
    read = [inventory(replica, token) for replica in replicas]
    assert read[0] == read[1], "the replicas read different configuration"
    stored = {
        (row["name"], row["provider"], row["state"]) for row in read[0]["provider-credentials"]
    }
    assert stored == {
        ("openai-key", "openai", "active"),
        ("own-key", "deepseek", "active"),
        *((f"{adapter}-key", f"builtin:{adapter}", "active") for adapter in enabled),
    }
    names = {row["name"] for row in read[0]["provider-deployments"]}
    assert names == {"openai", "own", *enabled}
    note(
        "administered",
        replica=first.name,
        written=[*writes, *enabled],
        refused=refusals,
        read_back=read[0],
    )


def access_token(replica: Replica, api_key: str) -> str:
    """Exchange the administrator's key for an access token."""
    grant = {
        "grant_type": "urn:ietf:params:oauth:grant-type:token-exchange",
        "subject_token": api_key,
        "subject_token_type": "urn:wyrd:oauth:token-type:api_key",
    }
    status, text = request(
        f"{replica.url}/auth/token",
        method="POST",
        headers={"content-type": "application/x-www-form-urlencoded"},
        body=urlencode(grant).encode(),
    )
    assert status == 200, f"{replica.name} issued no token: {status}"
    return json.loads(text)["access_token"]


def operate(sha: str, home: Path, *args: str, typed: str = "") -> str:
    """Run one operator command of build ``sha`` and return its output."""
    done = subprocess.run(
        [preserved(sha)[0], *args],
        cwd=home,
        env=server_env(home),
        input=typed,
        capture_output=True,
        text=True,
    )
    assert done.returncode == 0, f"wyrd-server {args[0]} failed: {done.stderr[-4000:]}"
    return done.stdout


def configure(home: Path, supplier: str, enabled: list[str]) -> None:
    """Write the server configuration sending every ``enabled`` adapter to the supplier.

    A build refuses an endpoint it does not know, so the older one must never
    start with the newer one's file.
    """
    endpoints = {"openai": f"{supplier}/v1"}
    endpoints |= {adapter: f"{supplier}{SERVED[adapter].base}" for adapter in enabled}
    (home / "server.toml").write_text(
        "[gateway.endpoints]\n"
        + "".join(f'{name} = "{url}"\n' for name, url in endpoints.items())
        + '[gateway.price_catalog]\nurl = "http://127.0.0.1:1/prices.json"\n'
    )


def prepare(home: Path, supplier: str) -> None:
    """Write the configuration and keys every replica of both builds mounts."""
    (home / "storage").mkdir()
    (home / "kms").mkdir()
    configure(home, supplier, [])
    signing = home / "signing.pem"
    subprocess.run(["openssl", "genpkey", "-algorithm", "ed25519", "-out", signing], check=True)
    wrapping = home / "kms" / "v1"
    wrapping.write_text(base64.b64encode(os.urandom(32)).decode())
    for secret in (signing, wrapping):
        secret.chmod(0o600)


def cutover(old: str, new: str, enabled: list[str], home: Path, supplier: str) -> None:
    """Upgrade the deployment in ``home`` from build ``old`` to ``new``, then roll it back."""
    prepare(home, supplier)
    operate(old, home, "migrate")
    older = start("old", old, home)
    setup = ("setup", "--tenant", TENANT, "--server", older[0].url)
    person = ("--admin-username", "operator", "--admin-password-stdin")
    disclosed = operate(old, home, *setup, *person, typed="a cutover test passphrase\n")
    key = next(
        line.removeprefix("admin_credential: ")
        for line in disclosed.splitlines()
        if line.startswith("admin_credential: ")
    )
    administer(older, access_token(older[0], key), supplier, [], reads=False)
    traffic = Traffic(key)
    traffic.open(older)

    drain(older, traffic)
    stop(older, traffic)
    operate(new, home, "migrate")
    note("migrated", build=new)
    configure(home, supplier, enabled)
    newer = start("new", new, home)
    token = access_token(newer[0], key)
    administer(newer, token, supplier, enabled, reads=True)
    none_remain_running(older)
    traffic.still_closed()
    traffic.models = KEYS | {
        f"{adapter}/{SERVED[adapter].model}": f"sk-{adapter}" for adapter in enabled
    }
    traffic.open(newer)

    drain(newer, traffic)
    traffic.models = KEYS
    written = inventory(newer[0], token)
    stop(newer, traffic)
    configure(home, supplier, [])
    read_alone(old, home, key, written, traffic)
    configure(home, supplier, enabled)
    newer = start("leaving", new, home)
    withdraw(newer, access_token(newer[0], key), enabled, traffic)
    stop(newer, traffic)
    configure(home, supplier, [])
    restored = start("restored", old, home)
    administer(restored, access_token(restored[0], key), supplier, [], reads=False)
    traffic.still_closed()
    traffic.open(restored)
    drain(restored, traffic)
    stop(restored, traffic)


def none_remain_running(replicas: list[Replica]) -> None:
    """Fail if a stopped replica's port answers again beside the newer build."""
    for replica in replicas:
        assert replica.process.poll() is not None and not replica.listening(), replica.name


def run(old: str, new: str, enabled: list[str]) -> None:
    """Drive the whole upgrade and rollback, recording it in ``target/cutover``.

    The record's name holds the enabled adapters and the outcome, so a failed run,
    or one enabling other adapters, never replaces the record of one that passed.
    """
    if old == new:
        raise SystemExit("the older and newer builds are the same commit")
    git("merge-base", "--is-ancestor", old, new)
    builds = [preserved(old)[1], preserved(new)[1]]
    if builds[0]["sha256"] == builds[1]["sha256"]:
        raise SystemExit("both commits preserved the same server")
    wrong_builds_are_refused(old, new)
    note("builds", old=builds[0], new=builds[1], enabled=enabled)
    supplier = ThreadingHTTPServer(("127.0.0.1", 0), Supplier)
    supplier.daemon_threads = True
    threading.Thread(target=supplier.serve_forever, daemon=True).start()
    outcome = "failed"
    try:
        with tempfile.TemporaryDirectory() as home:
            try:
                cutover(old, new, enabled, Path(home), f"http://127.0.0.1:{supplier.server_port}")
            finally:
                for process in Replica.launched:
                    process.kill()
                    process.wait()
        outcome = "passed"
    finally:
        supplier.shutdown()
        record = BUILDS / (
            f"record-{old[:10]}-{new[:10]}-{'+'.join(sorted(enabled)) or 'reader'}-{outcome}.json"
        )
        note(outcome, record=record.name)
        record.write_text(json.dumps(RECORD, indent=2))


def main() -> None:
    """Run the requested half of the lane."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("step", choices=["build", "run"])
    parser.add_argument("old", type=commit, help="commit of the build being replaced")
    parser.add_argument("new", type=commit, help="commit of the build replacing it")
    parser.add_argument(
        "--enabled",
        default="",
        help="comma-separated built-in adapters the newer build must accept",
    )
    options = parser.parse_args()
    enabled = [adapter for adapter in options.enabled.split(",") if adapter]
    if unknown := set(enabled) - set(SERVED):
        parser.error(f"no model is known for adapters: {sorted(unknown)}")
    if options.step == "build":
        build([options.old, options.new])
    else:
        run(options.old, options.new, enabled)


if __name__ == "__main__":
    main()
