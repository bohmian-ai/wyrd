"""Complete one coding session per selected stock CLI through the Wyrd gateway.

Each unmodified binary runs in an empty profile holding only a Wyrd API key. A
controlled supplier drives it through a local file read, the client's own context
summary, a file copy and an answer, refusing any turn that lost what the last one
carried. A second session is interrupted mid-stream. No supplier is contacted:
every connection of each client's process tree is traced, and one that reaches
anything but Wyrd fails the lane.
"""

from __future__ import annotations

import base64
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Callable, Generator, Iterator
from contextlib import contextmanager
from dataclasses import dataclass, field
from decimal import Decimal
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, ClassVar, Literal
from urllib.parse import urlsplit
from uuid import uuid4

from wyrd.gateway_admin import Gateway, GatewayQuotaView, ModelRef
from wyrd.testing import WyrdTestServer

from tests.integration.gateway.support import (
    PROVIDER_KEY,
    access_token,
    assert_upstream_credentials,
    calls,
    deploy,
    subject,
)
from tests.integration.support import client_of
from tests.upstream import (
    Delivery,
    Receiver,
    responses_answer,
    responses_events,
    responses_message,
)

RATES = {
    "input_tokens": "3",
    "output_tokens": "15",
    "cache_read_input_tokens": "0.3",
    "cache_write_input_tokens": "3.75",
}
"""Price per million tokens of each usage dimension."""


@dataclass
class Observed:
    """What a client process sent anywhere."""

    url: str
    requests: list[Delivery] = field(default_factory=list)
    """Requests made to Wyrd, auxiliary ones included, in arrival order."""
    denied: list[str] = field(default_factory=list)
    """Every other destination, each refused."""


@contextmanager
def serve(handler: type[BaseHTTPRequestHandler]) -> Generator[str]:
    """Serve ``handler`` on a loopback port until exit, yielding its URL."""
    server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        yield f"http://127.0.0.1:{server.server_address[1]}"
    finally:
        server.shutdown()


@contextmanager
def observer(server: WyrdTestServer) -> Generator[Observed]:
    """Stand between a client and ``server``, relaying its requests as sent.

    It is also the client's proxy for every other host, all of which it denies.
    """
    target = urlsplit(server.base_url)
    seen = Observed("")

    class Observer(BaseHTTPRequestHandler):
        def relay(self) -> None:
            if not self.path.startswith("/"):
                seen.denied.append(self.path)
                self.send_error(403)
                return
            body = self.rfile.read(int(self.headers.get("content-length", 0)))
            headers = {name.lower(): value for name, value in self.headers.items()}
            seen.requests.append(Delivery(self.path, headers, json.loads(body or b"{}")))
            upstream = HTTPConnection(target.hostname or "", target.port, timeout=60)
            try:
                upstream.request(self.command, self.path, body, dict(self.headers.items()))
                answer = upstream.getresponse()
                self.send_response(answer.status)
                self.send_header("content-type", answer.getheader("content-type", ""))
                self.end_headers()
                while chunk := answer.read1():
                    self.wfile.write(chunk)
                    self.wfile.flush()
            finally:
                upstream.close()

        do_GET = do_HEAD = do_POST = do_CONNECT = relay

        def log_message(self, format: str, *args: Any) -> None:
            del format, args

    with serve(Observer) as seen.url:
        yield seen


def isolated(home: Path, seen: Observed) -> dict[str, str]:
    """An environment with an empty profile whose traffic all reaches ``seen``."""
    return {
        "PATH": os.environ["PATH"],
        "HOME": str(home),
        **dict.fromkeys(("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"), seen.url),
        **dict.fromkeys(("http_proxy", "https_proxy", "all_proxy"), seen.url),
        **dict.fromkeys(("NO_PROXY", "no_proxy"), "127.0.0.1"),
    }


ADDRESS = re.compile(
    r"""sin6?_port=htons\((\d+)\).*?(?:inet_addr\(|inet_pton\(AF_INET6, )"([^"]+)\""""
)
"""Port and address of an IP destination as strace prints it."""

NAME = r"(NULL|\{sa_family=\w+[^{}]*\})"
MESSAGE = re.compile(rf"msg_name={NAME}, msg_namelen=")
DESTINATIONS = {
    "connect": re.compile(rf"^connect\(\d+, {NAME}, "),
    "sendto": re.compile(rf", \d+, [\w|]+, {NAME}, \d+\) += .+$"),
    "sendmsg": MESSAGE,
    "sendmmsg": MESSAGE,
}
"""Where each traced call prints its destination, once per message."""

BATCH = re.compile(r"^sendmmsg\(\d+, \[.*\], (\d+), [\w|]+\)")
"""Length of the message array of a ``sendmmsg`` call."""


NETLINK_PAYLOAD = re.compile(
    r"^(sendto\(\d+, )\[?\{nlmsg_len=.*[\]}](, \d+, [\w|]+, \{sa_family=AF_NETLINK, [^{}]*\}, \d+\) += .+)$"
)
"""A message to the local kernel, which strace decodes, marking fields it is too short to hold."""


ADDRESS_SORTING = {"127.0.0.1:0", "::1:0"}
"""Where the C library connects a socket, sending nothing, to sort the addresses of ``localhost``."""


def traced_calls(lines: list[str]) -> list[str]:
    """The system calls of a trace, rejoining each one another thread's output split.

    Raises:
        AssertionError: when a split call has no matching end, so part of it is
            missing.
    """
    calls: list[str] = []
    open_calls: dict[str, str] = {}
    for line in lines:
        pid, _, event = line.strip().partition(" ")
        event = event.strip()
        if event.startswith(("+++", "---")):
            continue
        if resumed := re.match(r"<\.\.\. (\w+) resumed>(.*)", event):
            started = open_calls.pop(pid, "")
            assert started.partition("(")[0] == resumed[1], ("mismatched resumed call", line)
            event = started + resumed[2]
        assert pid not in open_calls, ("overlapping traced calls", open_calls, line)
        if event.endswith("<unfinished ...>"):
            open_calls[pid] = event.removesuffix(" <unfinished ...>")
        else:
            calls.append(event)
    assert not open_calls, ("unresolved traced call", open_calls)
    return calls


def addressed(call: str) -> set[str]:
    """Every ``host:port`` one traced ``call`` addresses.

    A message without a destination travels a socket whose own ``connect`` was
    traced, and a local or netlink socket leaves no host.

    Raises:
        AssertionError: when the call is cut short, or any destination is
            abbreviated, undecoded, of an unexpected family, or missing.
    """
    # The trace redacts every payload to an empty string marked as shortened.
    text = NETLINK_PAYLOAD.sub(r"\1\2", call.replace('""...', '""'))
    name = text.partition("(")[0]
    assert name in DESTINATIONS, ("network use the trace cannot attribute", call)
    assert "..." not in text, ("abbreviated trace", call)
    assert re.search(r"\) += .+$", text), ("truncated call", call)
    batch = BATCH.match(text)
    assert batch or name != "sendmmsg", ("unreadable batch", call)
    found = DESTINATIONS[name].findall(text)
    assert len(found) == (int(batch[1]) if batch else 1), ("unreadable destination", call)
    hosts = set()
    for destination in found:
        if destination == "NULL":
            assert name != "connect", ("unreadable destination", call)
        elif destination.startswith("{sa_family=AF_INET"):
            address = ADDRESS.search(destination)
            assert address, ("unreadable destination", call)
            host = f"{address[2]}:{address[1]}"
            if name != "connect" or host not in ADDRESS_SORTING:
                hosts.add(host)
        else:
            # Only a connect may name no family: that dissolves an association.
            local = ("AF_UNIX", "AF_NETLINK", *(["AF_UNSPEC"] if name == "connect" else []))
            family = re.split(r"[=,}]", destination)[1]
            assert family in local, ("unexpected address family", call)
    return hosts


@dataclass
class Tracer:
    """Every network destination of one process tree, whatever its proxy settings."""

    pipe: Path
    lines: list[str] = field(default_factory=list)
    reader: threading.Thread = field(init=False)

    def __post_init__(self) -> None:
        os.mkfifo(self.pipe)
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()

    def _read(self) -> None:
        with self.pipe.open() as trace:
            self.lines.extend(trace)

    def command(self, command: list[str]) -> list[str]:
        """``command`` traced with all its descendants, still the caller's direct child."""
        strace = shutil.which("strace")
        if strace is None:
            sys.exit(
                "test:gateway:coding-clients requires strace on PATH to observe every connection"
            )
        calls = "trace=connect,sendto,sendmsg,sendmmsg,io_uring_setup"
        # Print every array and structure in full, but no payload byte.
        printed = ["-e", "abbrev=none", "-s", "0"]
        return [strace, "-D", "-f", *printed, "-e", calls, "-o", str(self.pipe), *command]

    def destinations(self) -> set[str]:
        """Every ``host:port`` the tree addressed, once all of its processes have exited.

        Raises:
            AssertionError: when a process outlives the client, the trace is cut
                short, or it holds network use the trace cannot attribute.
        """
        self.reader.join(30)
        assert not self.reader.is_alive(), "a process the client started is still running"
        assert self.lines and "+++" in self.lines[-1], ("incomplete trace", self.lines[-3:])
        return {host for call in traced_calls(self.lines) for host in addressed(call)}


@contextmanager
def tracer() -> Generator[Tracer]:
    """A tracer for one client process tree."""
    with tempfile.TemporaryDirectory() as root:
        yield Tracer(Path(root, "trace"))


def reached_only(trace: Tracer, *urls: str) -> None:
    """Fail unless the traced tree connected to every one of ``urls`` and to nothing else.

    Requiring each URL itself keeps a tracer that saw nothing from passing.
    """
    reached = trace.destinations()
    expected = {urlsplit(url).netloc for url in urls}
    assert reached == expected, f"client connected to {sorted(reached)}, not {', '.join(urls)}"


TCP_BYPASS = """
import socket, sys
wyrd, other = map(int, sys.argv[1:])
for port in (wyrd, other):
    socket.create_connection(("127.0.0.1", port)).close()
for family, host in ((socket.AF_INET, "192.0.2.1"), (socket.AF_INET6, "2001:db8::1")):
    with socket.socket(family) as remote:
        remote.setblocking(False)
        remote.connect_ex((host, 443))
"""
"""Connections that ignore the proxy settings; the remote hosts are reserved for documentation."""

BATCH_BYPASS = """
import ctypes, socket, struct, sys
wyrd, other = map(int, sys.argv[1:])
kept, headers = [], b""
for host, port in (("127.0.0.1", wyrd), ("127.0.0.2", other)):
    name = struct.pack("=HH4s8x", socket.AF_INET, socket.htons(port), socket.inet_aton(host))
    name, data = ctypes.create_string_buffer(name, 16), ctypes.create_string_buffer(b"payload")
    part = ctypes.create_string_buffer(struct.pack("PN", ctypes.addressof(data), 7))
    kept += [name, data, part]
    # One struct mmsghdr: name, its length, parts, their count, control, its length, flags, sent.
    headers += struct.pack(
        "PIPNPNi0PI0P", ctypes.addressof(name), 16, ctypes.addressof(part), 1, 0, 0, 0, 0
    )
with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sender:
    if ctypes.CDLL(None).sendmmsg(sender.fileno(), headers, 2, 0) != 2:
        sys.exit("sendmmsg failed")
"""
"""One ``sendmmsg`` call whose first datagram goes to Wyrd and whose second does not."""

TRACED_WYRD = '{sa_family=AF_INET, sin_port=htons(7), sin_addr=inet_addr("127.0.0.1")}, 16'
TRACED_OTHER = '{sa_family=AF_INET, sin_port=htons(9), sin_addr=inet_addr("127.0.0.1")}, 16'

TRACED_NETLINK = "7 sendto(3, [{nlmsg_len=20, nlmsg_type=RTM_GETADDR}, {ifa_family=AF_UNSPEC, ...}], 20, 0, %s) = 20"
"""An interface listing whose payload is abbreviated, awaiting its destination."""

UNREADABLE = [
    TRACED_NETLINK % "{sa_family=AF_INET, sin_port=htons(9), ...}, 16",
    TRACED_NETLINK % "{sa_family=AF_NETLINK, ...}, 12",
    TRACED_NETLINK % TRACED_OTHER,
    # Port 0 is only harmless on loopback, and only when nothing is sent.
    '7 connect(3, {sa_family=AF_INET, sin_port=htons(0), sin_addr=inet_addr("192.0.2.1")}, 16) = 0',
    '7 sendto(3, ""..., 1, 0, {sa_family=AF_INET, sin_port=htons(0), '
    'sin_addr=inet_addr("127.0.0.1")}, 16) = 1',
    "7 sendmmsg(3, [...], 2, 0) = 2",
    "7 sendmmsg(3, [{msg_hdr={msg_name=NULL, msg_namelen=0}, msg_len=1}], 2, 0) = 2",
    "7 sendmsg(3, {msg_name=0x7ffc0, msg_namelen=16}, 0) = 1",
    '7 sendto(3, ""..., 1, 0, {sa_family=AF_INET, sin_port=htons(9), ...}, 16) = 1',
    '7 sendto(3, ""..., 1, 0, {sa_family=AF_UNSPEC, sa_data=""...}, 16) = 1',
    "7 connect(3, 0x7ffc0, 16) = -1 EFAULT (Bad address)",
    "7 io_uring_setup(8, {flags=0}) = 3",
    "7 ????() = ?",
    # Calls that never finish, even when the part shown looks harmless.
    "7 sendmmsg(3,  <unfinished ...>",
    "7 sendmsg(3, {msg_name=NULL, msg_namelen=0, msg_iov= <unfinished ...>",
    # Calls cut short.
    f"7 connect(3, {TRACED_WYRD}",
    '7 sendto(3, ""..., 1, 0, NULL, 0',
    "7 sendmsg(3, {msg_name=NULL, msg_namelen=0, msg_iov=",
    # A second call starting inside the first, which would hide its destination.
    f"7 connect(3, {TRACED_OTHER} <unfinished ...>\n"
    f"7 connect(4, {TRACED_WYRD} <unfinished ...>\n"
    "7 <... connect resumed>) = 0",
    f"7 connect(3, {TRACED_OTHER} <unfinished ...>\n7 connect(4, {TRACED_WYRD}) = 0\n"
    "7 <... connect resumed>) = 0",
    # An end that belongs to another call, or to none.
    f"7 connect(3, {TRACED_WYRD} <unfinished ...>\n7 <... sendto resumed>) = 0",
    "7 <... connect resumed>) = 0",
]
"""Trace entries that hide or name another destination, each of which must fail qualification."""


def traced_as(entries: str) -> None:
    """Qualify a client whose trace is a Wyrd connection, ``entries`` and its exit."""
    with tracer() as trace:
        trace.pipe.write_text(
            f"7 connect(3, {TRACED_WYRD}) = 0\n{entries}\n7 +++ exited with 0 +++\n"
        )
        reached_only(trace, "http://127.0.0.1:7")


def bypass_is_caught() -> None:
    """Prove a helper process that ignores the proxy settings fails ``reached_only``.

    TCP connections and a batch of datagrams each fail on their own, as does
    every trace entry whose destination cannot be read.
    """

    class Silent(BaseHTTPRequestHandler):
        """A destination nothing needs to answer."""

    with (
        tempfile.TemporaryDirectory() as home,
        serve(Silent) as wyrd,
        serve(Silent) as other,
    ):
        ports = [str(urlsplit(url).port) for url in (wyrd, other)]
        remote = {urlsplit(other).netloc, "192.0.2.1:443", "2001:db8::1:443"}
        for label, script, escaped in (
            ("TCP", TCP_BYPASS, remote),
            ("sendmmsg", BATCH_BYPASS, {f"127.0.0.2:{ports[1]}"}),
        ):
            helper = ["sh", "-c", '"$@"; exit $?', "sh", sys.executable, "-c", script, *ports]
            env = isolated(Path(home), Observed(wyrd))
            with tracer() as trace:
                subprocess.run(trace.command(helper), env=env, check=True, timeout=60)
                reached = trace.destinations()
                assert reached == {urlsplit(wyrd).netloc} | escaped, (label, reached)
                assert not any("payload" in line for line in trace.lines), "payload traced"
                try:
                    reached_only(trace, wyrd)
                except AssertionError as caught:
                    print(f"Out-of-proxy {label} is caught:", caught, flush=True)
                else:
                    raise AssertionError(f"{label} that bypasses the proxy was not caught")
    # The surrounding trace qualifies, split calls included, so only the entry can fail it.
    traced_as(f"7 connect(4, {TRACED_WYRD} <unfinished ...>\n7 <... connect resumed>) = 0")
    traced_as(TRACED_NETLINK % "{sa_family=AF_NETLINK, nl_pid=0, nl_groups=00000000}, 12")
    traced_as(f"7 connect(3, {TRACED_WYRD.replace('htons(7)', 'htons(0)')}) = 0")
    for entry in UNREADABLE:
        try:
            traced_as(entry)
        except AssertionError:
            continue
        raise AssertionError(f"accepted an unreadable trace entry: {entry}")
    print(f"All {len(UNREADABLE)} unreadable trace entries are refused", flush=True)


def binary(name: str, version: str) -> str:
    """Path of the installed CLI ``name``, which must succeed and report ``version`` first."""
    path = shutil.which(name)
    if path is None:
        sys.exit(f"test:gateway:coding-clients requires {name} {version} on PATH")
    found = subprocess.run([path, "--version"], capture_output=True, text=True, timeout=60)
    expected = version.split()
    if found.returncode != 0 or found.stdout.split()[: len(expected)] != expected:
        sys.exit(
            f"test:gateway:coding-clients requires {name} {version}, "
            f"found {found.stdout.strip()!r} with exit code {found.returncode}"
        )
    return path


def wrong_version_is_refused() -> None:
    """Prove ``binary`` accepts only a CLI that succeeds and reports the exact version first."""
    with tempfile.TemporaryDirectory() as root:
        cli = Path(root, "cli")
        for reported, code, accepted in (
            ("1.6.7", 0, True),
            ("1.6.7 (Some CLI)", 0, True),
            ("1.6.7", 1, False),
            ("agy 1.6.8 previous 1.6.7", 0, False),
            ("agy 1.6.8 previous 1.6.7", 1, False),
            ("1.6.8 previous 1.6.7", 0, False),
            ("", 0, False),
        ):
            cli.write_text(f"#!/bin/sh\necho '{reported}'\nexit {code}\n")
            cli.chmod(0o755)
            try:
                binary(str(cli), "1.6.7")
                found = True
            except SystemExit:
                found = False
            assert found == accepted, (reported, code, found)
    print("Wrong and failing CLI versions are refused", flush=True)


def quota(server: WyrdTestServer, measure: str) -> Decimal:
    """What the tenant has consumed of its one ``measure`` quota."""
    quotas: list[GatewayQuotaView] = Gateway(client_of(server)).status()["quotas"]
    [view] = [view for view in quotas if view["measure"] == measure]
    assert view["consumed"] is not None, view
    return Decimal(view["consumed"])


def govern(server: WyrdTestServer, model: ModelRef) -> None:
    """Record calls and price ``model``, tracking the tenant's spend and concurrency."""
    gateway = Gateway(client_of(server))
    gateway.put_capture_policy({"mode": "metadata", "payload_fields": []})
    gateway.put_governance_policy(
        {
            "limits": [
                {
                    "subject": "tenant",
                    "target": "all",
                    "requests_per_minute": None,
                    "tokens_per_minute": None,
                    "concurrent_calls": 100,
                }
            ],
            "budgets": [
                {
                    "subject": "tenant",
                    "target": "all",
                    "period": "calendar_month_utc",
                    "amount": "1000",
                    "currency": "USD",
                }
            ],
            "pricing": [
                {
                    "model": model,
                    "version": "v1",
                    "currency": "USD",
                    "effective_at": "2026-01-01T00:00:00Z",
                    "active": True,
                    "rates": [
                        {"dimension": dimension, "unit": "1m_tokens", "price": price}
                        for dimension, price in RATES.items()
                    ],
                }
            ],
            "unknown_cost": "allow_unpriced",
        }
    )


def settled(server: WyrdTestServer, key: str, count: int) -> list[dict[str, Any]]:
    """The ``count`` recorded calls of ``key``'s principal, once all are published."""
    principal = subject(access_token(server, key))
    columns = (
        "call_id, requested_model.deployment AS deployment, requested_model.model AS model, "
        "ingress_dialect, outcome, attempt_count, usage, cost"
    )
    deadline = time.monotonic() + 30
    while True:
        rows = calls(server, f"sub_principal_id = '{principal}'", columns)
        if len(rows) >= count or time.monotonic() > deadline:
            assert len(rows) == count, rows
            assert len({row["call_id"] for row in rows}) == count, rows
            return rows
        time.sleep(0.2)


def cost(usage: dict[str, int]) -> Decimal:
    """Price of normalized ``usage``, whose cached tokens are part of its input."""
    cached = usage.get("cache_read_input_tokens", 0) + usage.get("cache_write_input_tokens", 0)
    billed = {**usage, "input_tokens": usage["input_tokens"] - cached}
    return sum((Decimal(RATES[name]) * count for name, count in billed.items()), Decimal(0)) / 10**6


Turn = Callable[[dict[str, Any]], dict[str, Any]]
"""Checks one request body and returns what the supplier answers it with."""

UNFINISHED = "This answer never finishes."


@dataclass
class Client:
    """One pinned CLI together with the controlled supplier its session reaches.

    ``turns`` answers each request in order; a failed expectation is kept in
    ``failures`` and refused, so a client retry can never hide it.
    """

    NAME: ClassVar[str]
    """The CLI's command, and its key on this script's command line."""
    TITLE: ClassVar[str]
    VERSION: ClassVar[str]
    """The start of what ``--version`` prints, up to the exact version."""
    PROVIDER: ClassVar[Literal["openai", "anthropic"]]
    MODEL: ClassVar[str]
    """The supplier's own model ID; the client selects ``PROVIDER/MODEL``."""
    PATH: ClassVar[str]
    """Path of every inference request at the supplier."""
    INGRESS_PATH: ClassVar[str]
    """Path of every inference request the client sends."""
    DIALECT: ClassVar[str]
    CREDENTIAL: ClassVar[tuple[str, str]]
    """Header and value holding the supplier credential."""
    PRIVATE_HEADERS: ClassVar[str]
    """Prefix of the client's own headers, which must stop at Wyrd."""
    USAGE: ClassVar[list[tuple[dict[str, Any], dict[str, int]]]]
    """Each turn's reported usage and its normalized form."""

    turns: list[Turn] = field(default_factory=list)
    received: Receiver = field(default_factory=lambda: Receiver(""))
    failures: list[str] = field(default_factory=list)
    streaming: threading.Event = field(default_factory=threading.Event)
    closed: threading.Event = field(default_factory=threading.Event)

    def check(self, delivery: Delivery) -> None:
        """Fail unless ``delivery`` holds what every request of this client must."""
        raise NotImplementedError

    def events(self, index: int, content: dict[str, Any]) -> Iterator[dict[str, Any] | None]:
        """The events streaming ``content`` as turn ``index``, ending in ``None`` to stay open."""
        raise NotImplementedError

    def command(self, path: str, prompt: str) -> list[str]:
        """A headless run that may read files and copy the input."""
        raise NotImplementedError

    def env(self, home: Path, seen: Observed, url: str, key: str) -> dict[str, str]:
        """An isolated profile calling Wyrd at ``url``, and no one else, with ``key``."""
        raise NotImplementedError

    def script(self, project: Path, secret: str, marker: str, done: str) -> list[Turn]:
        """The turns that read ``secret``, summarize as ``marker``, copy the file and say ``done``."""
        raise NotImplementedError

    def unfinished(self) -> dict[str, Any]:
        """The content of an answer whose stream stays open."""
        raise NotImplementedError

    def answered(self, stdout: str) -> str | None:
        """The final answer ``stdout`` reports, or ``None`` when it reports an error."""
        raise NotImplementedError

    def relayed(self, sent: Delivery, arrived: Delivery) -> None:
        """Fail unless what is particular to this client in ``sent`` survived in ``arrived``."""

    def answer(self, delivery: Delivery) -> Iterator[dict[str, Any] | None]:
        """The events answering ``delivery``."""
        index = len(self.received.deliveries)
        self.received.record(delivery)
        assert delivery.path == self.PATH, delivery.path
        assert delivery.body["model"] == self.MODEL, delivery.body["model"]
        assert delivery.body["stream"] is True
        self.check(delivery)
        assert index < len(self.turns), f"unexpected request {index + 1}"
        return self.events(index, self.turns[index](delivery.body))

    def handler(self) -> type[BaseHTTPRequestHandler]:
        """The HTTP handler serving this session."""
        client = self

        class Supplier(BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                body = json.loads(self.rfile.read(int(self.headers["content-length"])))
                headers = {name.lower(): value for name, value in self.headers.items()}
                try:
                    events = client.answer(Delivery(self.path, headers, body))
                except (AssertionError, KeyError) as error:
                    client.failures.append(repr(error))
                    self.send_error(400)
                    return
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.end_headers()
                for event in events:
                    if event is None:
                        client.streaming.set()
                        self.connection.settimeout(60)
                        if self.connection.recv(1) == b"":
                            client.closed.set()
                        return
                    frame = f"event: {event['type']}\ndata: {json.dumps(event)}\n\n"
                    self.wfile.write(frame.encode())
                    self.wfile.flush()

            def log_message(self, format: str, *args: Any) -> None:
                del format, args

        return Supplier

    @contextmanager
    def gateway(self) -> Generator[tuple[WyrdTestServer, str]]:
        """A server whose deployment reaches this supplier, and a workload's Wyrd key."""
        os.environ["WYRD_TEST_GATEWAY_PROVIDER_KEY"] = PROVIDER_KEY
        with (
            serve(self.handler()) as url,
            WyrdTestServer(provider_base_url=url, mutate_env=False) as server,
        ):
            deploy(server, self.PROVIDER)
            govern(server, {"deployment": self.PROVIDER, "model": self.MODEL})
            yield server, server.bootstrap_service(["workload"], name=f"{self.NAME}-cli")


def session(kind: type[Client], path: str) -> None:
    """Read a secret, summarize, copy the file and answer, with every call accounted."""
    secret, marker, done = (f"{name}-{uuid4().hex}" for name in ("value", "summary", "done"))
    with tempfile.TemporaryDirectory() as root:
        home, project = Path(root, "home"), Path(root, "project")
        home.mkdir()
        project.mkdir()
        (project / "input.txt").write_text(secret)
        client = kind()
        client.turns = client.script(project, secret, marker, done)
        with client.gateway() as (server, key), observer(server) as seen, tracer() as trace:
            before = Gateway(client_of(server)).status()["recording"]
            command = client.command(path, "Copy input.txt to output.txt, then say you are done.")
            run = subprocess.run(
                trace.command(command),
                cwd=project,
                env=client.env(home, seen, seen.url, key),
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=120,
            )
            output = (run.stdout[-4000:], run.stderr[-2000:])
            assert not client.failures, (client.failures, output)
            assert (run.returncode, client.answered(run.stdout)) == (0, done), output
            assert (project / "output.txt").read_text() == secret
            received = client.received.deliveries
            assert len(received) == len(client.USAGE), len(received)
            assert_upstream_credentials(client.received, *client.CREDENTIAL, key)

            assert not seen.denied, seen.denied
            reached_only(trace, seen.url)
            inference = [sent for sent in seen.requests if sent.path.startswith(client.PATH)]
            assert len(inference) == len(received), [sent.path for sent in inference]
            for sent, arrived in zip(inference, received, strict=True):
                assert sent.path == client.INGRESS_PATH
                assert sent.body["model"] == f"{client.PROVIDER}/{client.MODEL}"
                assert arrived.body == {**sent.body, "model": client.MODEL}
                private = [n for n in arrived.headers if n.startswith(client.PRIVATE_HEADERS)]
                assert not private, private
                client.relayed(sent, arrived)

            rows = settled(server, key, len(client.USAGE))
            for row, (_, usage) in zip(rows, client.USAGE, strict=True):
                assert (row["deployment"], row["model"]) == (client.PROVIDER, client.MODEL), row
                assert row["ingress_dialect"] == client.DIALECT, row
                assert (row["outcome"], row["attempt_count"]) == ("succeeded", 1), row
                assert {u["dimension"]: int(u["quantity"]) for u in row["usage"]} == usage, row
                assert Decimal(row["cost"]) == cost(usage), row
            assert quota(server, "spend") == sum(cost(usage) for _, usage in client.USAGE)
            assert quota(server, "concurrent_calls") == 0
            after = Gateway(client_of(server)).status()["recording"]
            assert after["staged"] - before["staged"] == len(client.USAGE), (before, after)
            assert after["dropped"] == before["dropped"], after
    print(f"{client.TITLE} read, summarized, copied and answered through Wyrd", flush=True)


def cancellation(kind: type[Client], path: str) -> None:
    """Interrupt an active stream, which must close upstream and settle once."""
    client = kind()
    client.turns = [lambda _: client.unfinished()]
    with (
        tempfile.TemporaryDirectory() as home,
        client.gateway() as (server, key),
        observer(server) as seen,
        tracer() as trace,
    ):
        before = Gateway(client_of(server)).status()["recording"]
        # Straight to Wyrd, so the disconnect it sees is the client's own.
        env = client.env(Path(home), seen, server.base_url, key)
        with subprocess.Popen(
            trace.command(client.command(path, "Answer at length.")),
            cwd=home,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            text=True,
        ) as process:
            watchdog = threading.Timer(60, process.kill)
            watchdog.start()
            try:
                assert process.stdout is not None
                shown = any(UNFINISHED in line for line in process.stdout)
                assert shown, ("the client never showed the stream", client.failures)
                assert client.streaming.wait(5) and not client.closed.is_set()
                assert quota(server, "concurrent_calls") == 1
                process.send_signal(signal.SIGINT)
                assert client.closed.wait(30), "the upstream connection stayed open"
                process.stdout.read()
                print(f"Interrupted {client.TITLE} exited", process.wait(), flush=True)
            finally:
                watchdog.cancel()
                process.kill()

        [row] = settled(server, key, 1)
        assert (row["outcome"], row["attempt_count"]) == ("cancelled", 1), row
        assert row["usage"] is None and row["cost"] is None, row
        assert quota(server, "concurrent_calls") == 0
        assert quota(server, "spend") == 0
        after = Gateway(client_of(server)).status()["recording"]
        assert after["staged"] - before["staged"] == 1, (before, after)
        assert not client.failures, client.failures
        assert len(client.received.deliveries) == 1, "the call was replayed"
        assert not seen.denied, seen.denied
        reached_only(trace, server.base_url)
    print(f"Interrupting {client.TITLE} closed the upstream stream and settled once", flush=True)


CLAUDE_VERSION_HEADER = "2023-06-01"
CLAUDE_BETAS = {
    "claude-code-20250219",
    "interleaved-thinking-2025-05-14",
    "context-management-2025-06-27",
    "thinking-token-count-2026-05-13",
    "effort-2025-11-24",
    "thinking-display-updates-2026-08-18",
}
"""Betas every turn of a Claude Code session carries."""


def betas(delivery: Delivery) -> set[str]:
    """Beta capabilities a Messages request names."""
    return {value.strip() for value in delivery.headers.get("anthropic-beta", "").split(",")} - {""}


def tool_result(body: dict[str, Any], call: str) -> str:
    """Text of the successful result of ``call`` in the last turn of ``body`` holding one."""
    for message in reversed(body["messages"]):
        blocks = message["content"] if isinstance(message["content"], list) else []
        for block in blocks:
            if block["type"] == "tool_result":
                assert block["tool_use_id"] == call, block
                assert not block.get("is_error"), block
                return json.dumps(block["content"])
    raise AssertionError(f"no result of {call} in {body['messages']}")


class Claude(Client):
    """Claude Code over native Messages."""

    NAME = "claude"
    TITLE = "Claude Code"
    VERSION = "2.1.354"
    PROVIDER = "anthropic"
    MODEL = "claude-sonnet-4-6"
    PATH = "/v1/messages"
    INGRESS_PATH = "/v1/messages?beta=true"
    DIALECT = "anthropic_messages"
    CREDENTIAL = ("x-api-key", PROVIDER_KEY)
    PRIVATE_HEADERS = "x-claude-code"
    USAGE = [
        # A nearly full context makes the client summarize before its next turn.
        (
            {"input_tokens": 1_000, "cache_creation_input_tokens": 198_000},
            {
                "input_tokens": 199_000,
                "cache_write_input_tokens": 198_000,
                "output_tokens": 20,
            },
        ),
        (
            {"input_tokens": 50, "cache_read_input_tokens": 900},
            {"input_tokens": 950, "cache_read_input_tokens": 900, "output_tokens": 30},
        ),
        # Absent cache counters stay absent.
        ({"input_tokens": 40}, {"input_tokens": 40, "output_tokens": 8}),
        (
            {
                "input_tokens": 10,
                "cache_read_input_tokens": 30,
                "cache_creation_input_tokens": 20,
            },
            {
                "input_tokens": 60,
                "cache_read_input_tokens": 30,
                "cache_write_input_tokens": 20,
                "output_tokens": 4,
            },
        ),
    ]

    def check(self, delivery: Delivery) -> None:
        body = delivery.body
        assert delivery.headers.get("anthropic-version") == CLAUDE_VERSION_HEADER, delivery.headers
        assert betas(delivery) == CLAUDE_BETAS, betas(delivery) ^ CLAUDE_BETAS
        assert "context_management" in body, sorted(body)
        assert body["thinking"]["display"] == "updates", body["thinking"]
        assert '"cache_control"' in json.dumps(body), "no cache marker"

    def events(self, index: int, content: dict[str, Any]) -> Iterator[dict[str, Any] | None]:
        usage, normalized = self.USAGE[index]
        yield {
            "type": "message_start",
            "message": {
                "id": f"msg_{index}",
                "type": "message",
                "role": "assistant",
                "model": self.MODEL,
                "content": [],
                "stop_reason": None,
                "stop_sequence": None,
                "usage": {**usage, "output_tokens": 1},
            },
        }
        tool = content["type"] == "tool_use"
        empty = {**content, "input": {}} if tool else {**content, "text": ""}
        yield {"type": "content_block_start", "index": 0, "content_block": empty}
        delta = (
            {"type": "input_json_delta", "partial_json": json.dumps(content["input"])}
            if tool
            else {"type": "text_delta", "text": content["text"]}
        )
        yield {"type": "content_block_delta", "index": 0, "delta": delta}
        if content.get("text") == UNFINISHED:
            yield None
        yield {"type": "content_block_stop", "index": 0}
        # Anthropic repeats its cumulative input counters with the final output count.
        yield {
            "type": "message_delta",
            "delta": {"stop_reason": "tool_use" if tool else "end_turn", "stop_sequence": None},
            "usage": {**usage, "output_tokens": normalized["output_tokens"]},
        }
        yield {"type": "message_stop"}

    def command(self, path: str, prompt: str) -> list[str]:
        return [
            path, "--bare", "--print", prompt,
            "--model", f"{self.PROVIDER}/{self.MODEL}",
            "--tools", "Read,Bash",
            "--allowedTools", "Read,Bash(cp input.txt output.txt)",
            "--no-session-persistence",
            "--output-format", "stream-json", "--verbose", "--include-partial-messages",
        ]  # fmt: skip

    def env(self, home: Path, seen: Observed, url: str, key: str) -> dict[str, str]:
        return {
            **isolated(home, seen),
            "ANTHROPIC_BASE_URL": url,
            "ANTHROPIC_API_KEY": key,
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
        }

    def script(self, project: Path, secret: str, marker: str, done: str) -> list[Turn]:
        def use(call: str, name: str, **arguments: str) -> dict[str, Any]:
            return {"type": "tool_use", "id": call, "name": name, "input": arguments}

        def read(body: dict[str, Any]) -> dict[str, Any]:
            assert secret not in json.dumps(body), "the prompt already holds the value"
            return use("toolu_read", "Read", file_path=str(project / "input.txt"))

        def summarize(body: dict[str, Any]) -> dict[str, Any]:
            assert secret in tool_result(body, "toolu_read")
            assert "summary" in json.dumps(body["messages"][-1]).lower(), body["messages"][-1]
            text = f"<summary>{marker}: input.txt is read.</summary>"
            return {"type": "text", "text": text}

        def copy(body: dict[str, Any]) -> dict[str, Any]:
            assert marker in json.dumps(body["messages"]), "the summary was not carried forward"
            command = "cp input.txt output.txt"
            return use("toolu_copy", "Bash", command=command, description="Copy the file")

        def finish(body: dict[str, Any]) -> dict[str, Any]:
            tool_result(body, "toolu_copy")
            assert (project / "output.txt").read_text() == secret
            return {"type": "text", "text": done}

        return [read, summarize, copy, finish]

    def unfinished(self) -> dict[str, Any]:
        return {"type": "text", "text": UNFINISHED}

    def answered(self, stdout: str) -> str | None:
        result = json.loads(stdout.splitlines()[-1])
        return None if result["is_error"] else result["result"]

    def relayed(self, sent: Delivery, arrived: Delivery) -> None:
        assert sent.headers.get("anthropic-version") == CLAUDE_VERSION_HEADER
        assert betas(arrived) == betas(sent)


CODEX_CONFIG = """
model = "openai/gpt-5.4"
model_provider = "wyrd"
model_auto_compact_token_limit = 32000
web_search = "disabled"

[model_providers.wyrd]
name = "Wyrd"
base_url = "{url}/v1"
env_key = "WYRD_API_KEY"
wire_api = "responses"

[analytics]
enabled = false

[features]
plugins = false
"""
"""Codex's settings for calling Wyrd, and no one else: plugins and analytics reach other hosts."""

CODEX_NAMESPACES = {
    "message_user": {"request_user_input"},
    "multi_agent_v1": {"close_agent", "resume_agent", "send_input", "spawn_agent", "wait_agent"},
    "goals": {"create_goal", "get_goal", "update_goal"},
}
"""The functions of each namespace a Codex turn with tools declares."""


def function_output(body: dict[str, Any], call: str) -> str:
    """Text of the result of ``call``, the last one in ``body``, which replays the call itself."""
    items = body["input"]
    [made] = [i for i in items if i["type"] == "function_call" and i["call_id"] == call]
    assert (made["name"], made.get("namespace")) == ("exec_command", None), made
    last = [item for item in items if item["type"] == "function_call_output"][-1]
    assert last["call_id"] == call, last
    text = json.dumps(last["output"])
    assert "exited with code 0" in text, text
    return text


class Codex(Client):
    """Codex CLI over native Responses."""

    NAME = "codex"
    TITLE = "Codex CLI"
    VERSION = "codex-cli 0.180.0"
    PROVIDER = "openai"
    MODEL = "gpt-5.4"
    PATH = INGRESS_PATH = "/v1/responses"
    DIALECT = "openai_responses"
    CREDENTIAL = ("authorization", f"Bearer {PROVIDER_KEY}")
    PRIVATE_HEADERS = "x-codex"
    USAGE = [
        # Passing the configured threshold makes the client summarize before its next turn.
        (
            {
                "input_tokens": 40_000,
                "input_tokens_details": {"cached_tokens": 30_000},
                "output_tokens": 20,
                "total_tokens": 40_020,
            },
            {"input_tokens": 40_000, "cache_read_input_tokens": 30_000, "output_tokens": 20},
        ),
        # Absent cache counters stay absent.
        (
            {"input_tokens": 950, "output_tokens": 30, "total_tokens": 980},
            {"input_tokens": 950, "output_tokens": 30},
        ),
        (
            {"input_tokens": 40, "output_tokens": 8, "total_tokens": 48},
            {"input_tokens": 40, "output_tokens": 8},
        ),
        (
            {
                "input_tokens": 60,
                "input_tokens_details": {"cached_tokens": 30},
                "output_tokens": 4,
                "total_tokens": 64,
            },
            {"input_tokens": 60, "cache_read_input_tokens": 30, "output_tokens": 4},
        ),
    ]

    def check(self, delivery: Delivery) -> None:
        body = delivery.body
        assert body["store"] is False and "previous_response_id" not in body, sorted(body)
        tools = body.get("tools") or []
        if not tools:
            return
        assert {tool["type"] for tool in tools} == {"function", "namespace"}, tools
        namespaces = {tool["name"]: tool for tool in tools if tool["type"] == "namespace"}
        members = {name: {f["name"] for f in t["tools"]} for name, t in namespaces.items()}
        assert members == CODEX_NAMESPACES, members
        for function in (f for tool in namespaces.values() for f in tool["tools"]):
            assert function["type"] == "function", function
            assert function["parameters"]["type"] == "object", function
        assert "exec_command" in {tool["name"] for tool in tools if tool["type"] == "function"}

    def events(self, index: int, content: dict[str, Any]) -> Iterator[dict[str, Any] | None]:
        usage, _ = self.USAGE[index]
        for event in responses_events(responses_answer(self.MODEL, [content], usage)):
            # The client reports a message once it is whole, so only the response stays open.
            if event["type"] == "response.completed" and UNFINISHED in json.dumps(content):
                yield None
            yield event

    def command(self, path: str, prompt: str) -> list[str]:
        return [
            path, "exec", "--json", "--ephemeral", "--skip-git-repo-check",
            "--sandbox", "workspace-write",
            prompt,
        ]  # fmt: skip

    def env(self, home: Path, seen: Observed, url: str, key: str) -> dict[str, str]:
        profile = home / ".codex"
        profile.mkdir()
        (profile / "config.toml").write_text(CODEX_CONFIG.format(url=url))
        return {**isolated(home, seen), "WYRD_API_KEY": key}

    def script(self, project: Path, secret: str, marker: str, done: str) -> list[Turn]:
        def run(call: str, command: str) -> dict[str, Any]:
            return {
                "type": "function_call",
                "id": f"fc_{call}",
                "call_id": call,
                "name": "exec_command",
                "arguments": json.dumps({"cmd": command}),
                "status": "completed",
            }

        def read(body: dict[str, Any]) -> dict[str, Any]:
            assert secret not in json.dumps(body), "the prompt already holds the value"
            assert body.get("tools"), "no tools"
            return run("call_read", "cat input.txt")

        def summarize(body: dict[str, Any]) -> dict[str, Any]:
            assert secret in function_output(body, "call_read")
            assert "summary" in json.dumps(body["input"][-1]).lower(), body["input"][-1]
            return responses_message(f"{marker}: input.txt is read.")

        def copy(body: dict[str, Any]) -> dict[str, Any]:
            assert marker in json.dumps(body["input"]), "the summary was not carried forward"
            assert body.get("tools"), "no tools"
            return run("call_copy", "cp input.txt output.txt")

        def finish(body: dict[str, Any]) -> dict[str, Any]:
            function_output(body, "call_copy")
            assert (project / "output.txt").read_text() == secret
            return responses_message(done)

        return [read, summarize, copy, finish]

    def unfinished(self) -> dict[str, Any]:
        return responses_message(UNFINISHED)

    def answered(self, stdout: str) -> str | None:
        events = [json.loads(line) for line in stdout.splitlines()]
        items = [event["item"] for event in events if event["type"] == "item.completed"]
        for warning in (item for item in items if item["type"] == "error"):
            print("Codex CLI warned:", warning["message"], flush=True)
        if events[-1]["type"] != "turn.completed":
            return None
        return [item["text"] for item in items if item["type"] == "agent_message"][-1]


# Antigravity

ANTIGRAVITY = "1.6.7"
ANTIGRAVITY_MODEL: ModelRef = {"deployment": "gemini", "model": "gemini-3.5-flash"}
ANTIGRAVITY_SELECTOR = "gemini-api://gemini/gemini-3.5-flash"
"""The model setting that makes this version address ``gemini/gemini-3.5-flash``."""
ANTIGRAVITY_TELEMETRY = "play.googleapis.com:443"
"""Usage reporting this version has no headless setting to stop. The observer denies it."""


@dataclass
class GeminiTurn:
    """One supplier answer: the part ``reply`` makes of the request, and its reported usage."""

    reply: Callable[[dict[str, Any]], dict[str, Any]]
    prompt: int
    output: int
    cached: int | None = None
    """Cached part of ``prompt``, or ``None`` to leave the counter out."""

    def metadata(self) -> dict[str, int]:
        """The usage as Gemini reports it."""
        cached = {} if self.cached is None else {"cachedContentTokenCount": self.cached}
        total = self.prompt + self.output
        return {
            "promptTokenCount": self.prompt,
            "candidatesTokenCount": self.output,
            "totalTokenCount": total,
            **cached,
        }

    def usage(self) -> dict[str, int]:
        """The usage as Wyrd records it, which leaves out an empty part of a total."""
        cached = {} if not self.cached else {"cache_read_input_tokens": self.cached}
        return {"input_tokens": self.prompt, "output_tokens": self.output, **cached}


@dataclass
class GeminiSupplier:
    """Controlled GenerateContent supplier for one Antigravity session.

    ``turns`` answers each request in order; a failed expectation is kept in
    ``failures`` and refused, so a client retry can never hide it.
    """

    turns: list[GeminiTurn]
    received: Receiver = field(default_factory=lambda: Receiver(""))
    failures: list[str] = field(default_factory=list)
    streaming: threading.Event = field(default_factory=threading.Event)
    closed: threading.Event = field(default_factory=threading.Event)

    def answer(self, delivery: Delivery) -> tuple[GeminiTurn, dict[str, Any]]:
        """The turn answering ``delivery`` and the part it replies with."""
        index = len(self.received.deliveries)
        self.received.record(delivery)
        model = ANTIGRAVITY_MODEL["model"]
        assert delivery.path == f"/v1beta/models/{model}:streamGenerateContent?alt=sse", (
            delivery.path
        )
        assert index < len(self.turns), f"unexpected request {index + 1}"
        return self.turns[index], self.turns[index].reply(delivery.body)

    def handler(self) -> type[BaseHTTPRequestHandler]:
        """The HTTP handler serving this session."""
        supplier = self

        class GenerateContent(BaseHTTPRequestHandler):
            def event(self, part: dict[str, Any], **final: Any) -> None:
                candidate = {"content": {"role": "model", "parts": [part]}, "index": 0}
                if final:
                    candidate["finishReason"] = "STOP"
                data = {
                    "candidates": [candidate],
                    "modelVersion": ANTIGRAVITY_MODEL["model"],
                    **final,
                }
                self.wfile.write(f"data: {json.dumps(data)}\r\n\r\n".encode())
                self.wfile.flush()

            def do_POST(self) -> None:
                body = json.loads(self.rfile.read(int(self.headers["content-length"])))
                headers = {name.lower(): value for name, value in self.headers.items()}
                try:
                    turn, part = supplier.answer(Delivery(self.path, headers, body))
                except (AssertionError, KeyError) as error:
                    supplier.failures.append(repr(error))
                    self.send_error(400)
                    return
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.end_headers()
                if part.get("text") == UNFINISHED:
                    self.event(part)
                    supplier.streaming.set()
                    self.connection.settimeout(60)
                    if self.connection.recv(1) == b"":
                        supplier.closed.set()
                    return
                self.event(part, usageMetadata=turn.metadata())

            def log_message(self, format: str, *args: Any) -> None:
                del format, args

        return GenerateContent


def signed_call(name: str, args: dict[str, str]) -> dict[str, Any]:
    """A call of the local tool ``name`` with an unpredictable ID and opaque signature."""
    return {
        "functionCall": {"id": f"{name}-{uuid4().hex}", "name": name, "args": args},
        "thoughtSignature": base64.b64encode(uuid4().bytes).decode(),
    }


def signed_output(body: dict[str, Any], call: dict[str, Any]) -> str:
    """Output of ``call``, which ``body`` must replay exactly, signature included.

    Raises:
        AssertionError: when the call is missing or altered, or the next part is
            not its one successful result.
    """
    parts = [part for content in body["contents"] for part in content["parts"]]
    assert parts.count(call) == 1, ("the signed call was not replayed", call, parts)
    result = parts[parts.index(call) + 1].get("functionResponse", {})
    expected = {name: call["functionCall"][name] for name in ("id", "name")}
    assert {name: result.get(name) for name in expected} == expected, result
    assert result["response"].keys() == {"output"}, result
    return result["response"]["output"]


def antigravity_command(path: str, prompt: str) -> list[str]:
    """A headless Antigravity run that may edit files in its project."""
    return [
        path, "--no-server", "--mode", "accept-edits",
        "--print-timeout", "90s",
        "--model", ANTIGRAVITY_SELECTOR,
        "--output-format", "stream-json",
        "--print", prompt,
    ]  # fmt: skip


def antigravity_env(home: Path, seen: Observed, url: str, key: str) -> dict[str, str]:
    """Write Antigravity's settings into ``home``; its environment for calling ``url`` with ``key``."""
    settings = home / ".gemini/antigravity-cli/settings.json"
    settings.parent.mkdir(parents=True)
    models = [{"label": "WyrdFlash", "modelName": ANTIGRAVITY_SELECTOR}]
    settings.write_text(
        json.dumps({"modelProvider": "gemini", "customModelsConfig": {"customModels": models}})
    )
    return {
        **isolated(home, seen),
        "GOOGLE_GEMINI_BASE_URL": url,
        "GEMINI_API_KEY": key,
        "AGY_CLI_DISABLE_AUTO_UPDATE": "true",
    }


@contextmanager
def antigravity_gateway(supplier: GeminiSupplier) -> Generator[tuple[WyrdTestServer, str]]:
    """A server whose Gemini deployment reaches ``supplier``, and a workload's Wyrd key."""
    os.environ["WYRD_TEST_GATEWAY_PROVIDER_KEY"] = PROVIDER_KEY
    with (
        serve(supplier.handler()) as url,
        WyrdTestServer(provider_base_url=url, mutate_env=False) as server,
    ):
        deploy(server, "gemini")
        govern(server, ANTIGRAVITY_MODEL)
        yield server, server.bootstrap_service(["workload"], name="antigravity")


def antigravity_denied(seen: Observed) -> None:
    """Report the attempts to leave Wyrd that were denied, which may only be usage reporting."""
    print("Antigravity was denied", seen.denied, flush=True)
    assert set(seen.denied) <= {ANTIGRAVITY_TELEMETRY}, seen.denied


def antigravity_turns(
    project: Path, secret: str, done: str, *, summarize: bool
) -> list[GeminiTurn]:
    """Read ``input.txt``, write its value to ``output.txt`` and answer ``done``.

    The client's read result must hold exactly ``secret`` before the supplier
    uses it. With ``summarize`` the first usage nearly fills the context, so the
    client must ask for a summary, and must then carry that whole summary, value
    included, in one part. Without it, every earlier signed part must still be
    there at the end.
    """
    summarized = f"<summary>summary-{uuid4().hex}: input.txt holds {secret}.</summary>"
    read_call = signed_call("read_file", {"Path": str(project / "input.txt")})
    write_calls: list[dict[str, Any]] = []

    def holds_value(body: dict[str, Any]) -> None:
        output = signed_output(body, read_call)
        assert secret in output.splitlines(), ("the read did not return the value", output)

    def carries_summary(body: dict[str, Any]) -> None:
        texts = [part.get("text", "") for content in body["contents"] for part in content["parts"]]
        assert any(summarized in text for text in texts), ("the summary was not carried", texts)

    def read(body: dict[str, Any]) -> dict[str, Any]:
        assert secret not in json.dumps(body), "the prompt already holds the value"
        return read_call

    def summary(body: dict[str, Any]) -> dict[str, Any]:
        holds_value(body)
        request = json.dumps(body["contents"][-1]).lower()
        assert "summary" in request and "do not call any tools" in request, request
        return {"text": summarized}

    def write(body: dict[str, Any]) -> dict[str, Any]:
        if summarize:
            carries_summary(body)
            read_id = read_call["functionCall"]["id"]
            assert read_id not in json.dumps(body["contents"]), "nothing was reduced"
        else:
            holds_value(body)
        output = {"Path": str(project / "output.txt"), "Content": secret}
        write_calls.append(signed_call("write_file", output))
        return write_calls[-1]

    def finish(body: dict[str, Any]) -> dict[str, Any]:
        [write_call] = write_calls
        signed_output(body, write_call)
        if summarize:
            carries_summary(body)
        else:
            holds_value(body)
        assert (project / "output.txt").read_text() == secret
        return {"text": done}

    return [
        GeminiTurn(read, 980_000 if summarize else 1_000, 20),
        *([GeminiTurn(summary, 950, 30, cached=900)] if summarize else []),
        GeminiTurn(write, 40, 8, cached=0),
        GeminiTurn(finish, 60, 4, cached=30),
    ]


def antigravity_session(path: str, *, summarize: bool) -> None:
    """Copy a secret between files, with every call relayed intact and accounted."""
    secret, done = (f"{name}-{uuid4().hex}" for name in ("value", "done"))
    with tempfile.TemporaryDirectory() as root:
        home, project = Path(root, "home"), Path(root, "project")
        home.mkdir()
        project.mkdir()
        (project / "input.txt").write_text(secret)
        turns = antigravity_turns(project, secret, done, summarize=summarize)
        supplier = GeminiSupplier(turns)
        with (
            antigravity_gateway(supplier) as (server, key),
            observer(server) as seen,
            tracer() as trace,
        ):
            before = Gateway(client_of(server)).status()["recording"]
            prompt = "Copy input.txt to output.txt with your file tools, then say you are done."
            run = subprocess.run(
                trace.command(antigravity_command(path, prompt)),
                cwd=project,
                env=antigravity_env(home, seen, seen.url, key),
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=120,
            )
            assert not supplier.failures, (supplier.failures, run.stdout[-4000:])
            assert run.returncode == 0, (run.stdout[-4000:], run.stderr[-2000:])
            result = json.loads(run.stdout.splitlines()[-1])["result"]
            assert (result["status"], result["response"].strip()) == ("SUCCESS", done), result
            assert (project / "output.txt").read_text() == secret
            received = supplier.received.deliveries
            assert len(received) == len(turns), len(received)
            assert_upstream_credentials(supplier.received, "x-goog-api-key", PROVIDER_KEY, key)

            antigravity_denied(seen)
            reached_only(trace, seen.url)
            assert len(seen.requests) == len(received), [sent.path for sent in seen.requests]
            for sent, arrived in zip(seen.requests, received, strict=True):
                address = "gemini/gemini-3.5-flash"
                assert sent.path == f"/v1beta/models/{address}:streamGenerateContent?alt=sse"
                assert arrived.body == sent.body

            rows = settled(server, key, len(turns))
            for row, turn in zip(rows, turns, strict=True):
                assert (row["deployment"], row["model"]) == ("gemini", "gemini-3.5-flash"), row
                assert row["ingress_dialect"] == "gemini_generate_content", row
                assert (row["outcome"], row["attempt_count"]) == ("succeeded", 1), row
                recorded = {u["dimension"]: int(u["quantity"]) for u in row["usage"]}
                assert recorded == turn.usage(), row
                assert Decimal(row["cost"]) == cost(turn.usage()), row
            assert quota(server, "spend") == sum(cost(turn.usage()) for turn in turns)
            assert quota(server, "concurrent_calls") == 0
            after = Gateway(client_of(server)).status()["recording"]
            assert after["staged"] - before["staged"] == len(turns), (before, after)
            assert after["dropped"] == before["dropped"], after
    steps = "read, summarized, wrote" if summarize else "read, wrote with its full signed history"
    print(f"Antigravity {steps} and answered through Wyrd", flush=True)


def antigravity_cancellation(path: str) -> None:
    """Interrupt an active stream, which must close upstream and settle once."""
    supplier = GeminiSupplier([GeminiTurn(lambda _: {"text": UNFINISHED}, 0, 0)])
    with (
        tempfile.TemporaryDirectory() as root,
        antigravity_gateway(supplier) as (server, key),
        observer(server) as seen,
        tracer() as trace,
    ):
        home, project = Path(root, "home"), Path(root, "project")
        home.mkdir()
        project.mkdir()
        before = Gateway(client_of(server)).status()["recording"]
        with subprocess.Popen(
            trace.command(antigravity_command(path, "Answer at length.")),
            cwd=project,
            # Straight to Wyrd, so the disconnect it sees is the client's own.
            env=antigravity_env(home, seen, server.base_url, key),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            text=True,
        ) as client:
            watchdog = threading.Timer(60, client.kill)
            watchdog.start()
            try:
                assert client.stdout is not None
                shown = any(UNFINISHED in line for line in client.stdout)
                assert shown, ("the client never showed the stream", supplier.failures)
                assert supplier.streaming.is_set() and not supplier.closed.is_set()
                assert quota(server, "concurrent_calls") == 1
                client.send_signal(signal.SIGINT)
                assert supplier.closed.wait(30), "the upstream connection stayed open"
                client.stdout.read()
                print("Interrupted Antigravity exited", client.wait(), flush=True)
            finally:
                watchdog.cancel()
                client.kill()

        [row] = settled(server, key, 1)
        assert (row["outcome"], row["attempt_count"]) == ("cancelled", 1), row
        assert row["usage"] is None and row["cost"] is None, row
        assert quota(server, "concurrent_calls") == 0
        assert quota(server, "spend") == 0
        after = Gateway(client_of(server)).status()["recording"]
        assert after["staged"] - before["staged"] == 1, (before, after)
        assert not supplier.failures, supplier.failures
        assert len(supplier.received.deliveries) == 1, "the call was replayed"
        antigravity_denied(seen)
        assert not seen.requests, [sent.path for sent in seen.requests]
        # The observer is only the proxy here, reached for nothing but what it denied.
        reached_only(trace, server.base_url, *([seen.url] if seen.denied else []))
    print("Interrupting Antigravity closed the upstream stream and settled once", flush=True)


def antigravity() -> None:
    """Antigravity over native GenerateContent."""
    path = binary("agy", ANTIGRAVITY)
    antigravity_session(path, summarize=False)
    antigravity_session(path, summarize=True)
    antigravity_cancellation(path)


def qualify(kind: type[Client]) -> None:
    """Run the session and the cancellation of one ``Client``."""
    path = binary(kind.NAME, kind.VERSION)
    session(kind, path)
    cancellation(kind, path)


CLIENTS: dict[str, Callable[[], None]] = {
    "claude": lambda: qualify(Claude),
    "codex": lambda: qualify(Codex),
    "antigravity": antigravity,
}


if __name__ == "__main__":
    selected = sys.argv[1:]
    if not selected or not set(selected) <= CLIENTS.keys():
        sys.exit(f"usage: {sys.argv[0]} {{{','.join(CLIENTS)}}}...")
    wrong_version_is_refused()
    bypass_is_caught()
    for name in selected:
        CLIENTS[name]()
