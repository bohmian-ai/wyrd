"""Exercise actual SDK writes through a selected listener and observe alternate dials."""

import asyncio
import json
import os
import socket
import ssl
import subprocess
import sys
import tempfile
from http.client import HTTPSConnection
from pathlib import Path
from time import monotonic, sleep
from urllib.parse import urlsplit
from uuid import uuid4

from pydantic import BaseModel
from wyrd.bifrost import Bifrost, TableConfig
from wyrd.testing import WyrdTestServer


class Row(BaseModel):
    value: int


def python_write() -> None:
    table = f"bifrost.datasets.python_{uuid4().hex}"
    client = Bifrost(TableConfig(Row, table))
    try:
        assert client.register() == "created"
        client.insert(Row(value=73))
        client.flush()
        assert client.sql(f"SELECT value FROM {table}", model=Row) == [Row(value=73)]
    finally:
        client.shutdown()


# Run each client in a fresh process so the fixture cannot inject a cached endpoint.
CLIENTS = {
    "python": [sys.executable, __file__, "write"],
    "typescript": ["node", "sdks/wyrd-sdk-ts/wyrd/tests/integration/transport.mjs"],
    "rust": [
        "cargo",
        "nextest",
        "run",
        "--locked",
        "-p",
        "wyrd-testing",
        "--test",
        "server_transport",
        "--run-ignored=only",
        "-E",
        "test(=startup_image_journey::kind_seed)",
    ],
}


async def pipe(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
    try:
        while data := await reader.read(65536):
            writer.write(data)
            await writer.drain()
    finally:
        writer.close()


def openssl(*args: str) -> None:
    subprocess.run(["openssl", *args], check=True, stderr=subprocess.PIPE)


def gateway(server: WyrdTestServer, env: dict[str, str], home: Path) -> None:
    """Drive real SDK traffic through a public HTTPS gateway and its trust controls.

    The public listener terminates TLS and forwards over a verified, encrypted
    hop to a same-host proxy, which reaches the server over loopback only:
    `application/grpc*` as h2c to the gRPC listener, everything else to HTTP.
    """
    ca, ca_key = home / "ca.pem", home / "ca.key"
    cert, key, csr = home / "gateway.pem", home / "gateway.key", home / "gateway.csr"
    extensions = home / "gateway.ext"
    extensions.write_text(
        "subjectAltName=IP:127.0.0.1\n"
        "basicConstraints=critical,CA:FALSE\n"
        "extendedKeyUsage=serverAuth\n"
    )
    openssl(
        "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        "-subj", "/CN=wyrd-gateway-test-ca",
        "-addext", "basicConstraints=critical,CA:TRUE",
        "-addext", "keyUsage=critical,keyCertSign,cRLSign",
        "-keyout", str(ca_key), "-out", str(ca),
    )  # fmt: skip
    openssl(
        "req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=127.0.0.1",
        "-keyout", str(key), "-out", str(csr),
    )  # fmt: skip
    openssl(
        "x509", "-req", "-in", str(csr), "-CA", str(ca), "-CAkey", str(ca_key),
        "-CAcreateserial", "-days", "1", "-extfile", str(extensions), "-out", str(cert),
    )  # fmt: skip
    grpc = urlsplit(server.grpc_url)
    access_log = home / "access.log"
    config = home / "Caddyfile"
    config.write_text(
        f"""{{
    admin off
    auto_https off
    servers {{
        protocols h1 h2
    }}
}}
https://127.0.0.1:18443 {{
    bind 127.0.0.1
    tls {cert} {key}
    log {{
        output file {access_log}
        format json
    }}
    reverse_proxy https://127.0.0.1:18445 {{
        flush_interval -1
        transport http {{
            tls_trust_pool file {ca}
            versions 2
        }}
    }}
}}
https://127.0.0.1:18446 {{
    bind 127.0.0.1
    tls {cert} {key}
    reverse_proxy https://127.0.0.1:18445
}}
https://127.0.0.1:18445 {{
    bind 127.0.0.1
    tls {cert} {key}
    @grpc header Content-Type application/grpc*
    handle @grpc {{
        reverse_proxy h2c://{grpc.hostname}:{grpc.port} {{
            flush_interval -1
        }}
    }}
    handle {{
        reverse_proxy {server.base_url} {{
            flush_interval -1
        }}
    }}
}}
"""
    )
    ctx = ssl.create_default_context(cafile=str(ca))
    ctx.set_alpn_protocols(["h2"])
    with subprocess.Popen(
        ["caddy", "run", "--config", str(config)],
        cwd=home,
        env={"PATH": os.environ["PATH"], "HOME": str(home)},
    ) as proxy:
        try:
            for _ in range(100):
                if proxy.poll() is not None:
                    raise RuntimeError("gateway exited before accepting traffic")
                try:
                    with socket.create_connection(
                        ("127.0.0.1", 18443), timeout=2
                    ) as sock:
                        with ctx.wrap_socket(sock, server_hostname="127.0.0.1") as tls:
                            assert tls.selected_alpn_protocol() == "h2"
                            break
                except ConnectionRefusedError:
                    sleep(0.05)
            else:
                raise TimeoutError("gateway did not start")
            # Identical upstream, first with its trust anchor and then without.
            for port, status in [(18445, 200), (18443, 200), (18446, 502)]:
                http = HTTPSConnection(
                    "127.0.0.1",
                    port,
                    context=ssl.create_default_context(cafile=str(ca)),
                    timeout=5,
                )
                try:
                    http.request("GET", "/healthz")
                    response = http.getresponse()
                    assert response.status == status, (port, response.status)
                    assert (response.read().strip() == b"ok") == (status == 200)
                finally:
                    http.close()
            print(
                "Loopback, verified upstream and untrusted upstream controls passed",
                flush=True,
            )
            native_health(ca, home)
            print(
                "Native gRPC completed with grpc-status 0 through the gateway",
                flush=True,
            )
            public = {k: v for k, v in env.items() if k != "WYRD_GRPC_URL"}
            public.update(
                WYRD_SERVER_URL="https://127.0.0.1:18443",
                SSL_CERT_FILE=str(ca),
                NODE_EXTRA_CA_CERTS=str(ca),
            )
            for name, command in CLIENTS.items():
                before = gateway_rpcs(access_log)
                print(name, "append and query through the gateway", flush=True)
                subprocess.run(command, env=public, check=True, timeout=300)
                assert (
                    gateway_rpcs(access_log) > before
                ), f"{name} sent no gRPC through the gateway"
            print(
                "SDK appends and queries round-tripped through the gateway", flush=True
            )
        finally:
            proxy.terminate()


def native_health(ca: Path, home: Path) -> None:
    """Call `grpc.health.v1.Health/Check` through the public gateway over HTTP/2.

    Every attempt must complete as native gRPC with its trailers. The sentinel
    reports NOT_SERVING until the fixture's readiness checks first pass, so
    the call repeats until it reports SERVING.
    """
    service = b"wyrd.v1.HealthSentinel"
    message = b"\x0a" + bytes([len(service)]) + service
    request = home / "health.req"
    request.write_bytes(b"\x00" + len(message).to_bytes(4, "big") + message)
    headers, body = home / "health.headers", home / "health.body"
    serving, not_serving = (
        b"\x00\x00\x00\x00\x02\x08\x01",
        b"\x00\x00\x00\x00\x02\x08\x02",
    )
    deadline = monotonic() + 30
    while True:
        subprocess.run(
            [
                "curl", "--http2", "--silent", "--show-error", "--fail",
                "--cacert", str(ca), "--max-time", "10",
                "-H", "content-type: application/grpc", "-H", "te: trailers",
                "--data-binary", f"@{request}", "--dump-header", str(headers), "--output", str(body),
                "https://127.0.0.1:18443/grpc.health.v1.Health/Check",
            ],
            check=True,
        )  # fmt: skip
        lines = [line.strip().lower() for line in headers.read_text().splitlines()]
        assert "" in lines, lines
        blank = lines.index("")
        initial, trailers = lines[:blank], [line for line in lines[blank + 1 :] if line]
        assert initial and initial[0].startswith("http/2 200"), initial
        assert "content-type: application/grpc" in initial, initial
        assert not any(line.startswith("grpc-status:") for line in initial), initial
        # Trailers follow the body: a buffering or h1-downgrading proxy drops them.
        assert "grpc-status: 0" in trailers, trailers
        status = body.read_bytes()
        if status != not_serving or monotonic() > deadline:
            break
        sleep(0.25)
    assert status == serving, status


def gateway_rpcs(access_log: Path) -> int:
    """Completed gRPC requests the public gateway logged, health checks excluded."""
    if not access_log.exists():
        return 0
    count = 0
    for line in access_log.read_text().splitlines():
        entry = json.loads(line)
        request = entry.get("request", {})
        kind = request.get("headers", {}).get("Content-Type", [""])[0]
        if (
            kind.startswith("application/grpc")
            and entry.get("status") == 200
            and request.get("proto") == "HTTP/2.0"
            and not request.get("uri", "").startswith("/grpc.health.v1.")
        ):
            count += 1
    return count


async def local(server: WyrdTestServer, env: dict[str, str]) -> None:
    target = urlsplit(server.grpc_url)
    attempts: set[int] = set()
    refused: int | None = None

    async def observe(
        reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        port = writer.get_extra_info("sockname")[1]
        attempts.add(port)
        if port == refused:
            writer.close()
            return
        upstream, out = await asyncio.open_connection(target.hostname, target.port)
        await asyncio.gather(
            pipe(reader, out), pipe(upstream, writer), return_exceptions=True
        )

    async with (
        await asyncio.start_server(observe, "127.0.0.1", 50051),
        await asyncio.start_server(observe, "127.0.0.1", 0) as alternate,
    ):
        override = alternate.sockets[0].getsockname()[1]
        derived = 50051
        failures = []
        for name, command in CLIENTS.items():
            for port, fail in [
                (derived, False),
                (override, False),
                (override, True),
            ]:
                env.pop("WYRD_GRPC_URL", None)
                if port == override:
                    env["WYRD_GRPC_URL"] = f"http://127.0.0.1:{override}"
                attempts.clear()
                refused = port if fail else None
                print(name, port, "refused" if fail else "round trip", flush=True)
                process = await asyncio.create_subprocess_exec(*command, env=env)
                try:
                    status = await asyncio.wait_for(process.wait(), timeout=120)
                except TimeoutError:
                    process.kill()
                    await process.wait()
                    raise
                if attempts != {port} or (status != 0) != fail:
                    failures.append((name, port, fail, attempts.copy(), status))
        assert not failures, failures


def deployed(phase: str, state: Path) -> None:
    """Verify an isolated native listener before and after an external certificate restart."""
    url = os.environ["WYRD_SERVER_URL"]
    origin = urlsplit(url)
    assert origin.scheme == "https" and origin.hostname
    context = ssl.create_default_context()
    context.set_alpn_protocols(["h2"])
    with socket.create_connection(
        (origin.hostname, origin.port or 443), timeout=5
    ) as sock:
        with context.wrap_socket(sock, server_hostname=origin.hostname) as tls:
            assert tls.selected_alpn_protocol() == "h2"
            leaf = tls.getpeercert(binary_form=True)
            assert leaf
    if phase == "after":
        assert leaf != state.read_bytes(), "restart still serves the old certificate"
    with tempfile.TemporaryDirectory() as home:
        env = {k: v for k, v in os.environ.items() if not k.startswith("WYRD_")}
        env.update(
            WYRD_CONFIG_HOME=home,
            WYRD_SERVER_URL=url,
            WYRD_API_KEY=os.environ["WYRD_API_KEY"],
            WYRD_STARTUP_STATE_DIR=home,
        )
        for command in CLIENTS.values():
            subprocess.run(command, env=env, check=True, timeout=120)
    if phase == "before":
        state.write_bytes(leaf)


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] in {"before", "after"}:
        deployed(sys.argv[1], Path(sys.argv[2]))
    elif sys.argv[1:] == ["write"]:
        python_write()
    else:
        assert sys.argv[1:] in ([], ["gateway"])
        with (
            WyrdTestServer(mutate_env=False) as fixture,
            tempfile.TemporaryDirectory() as home,
        ):
            clean = {k: v for k, v in os.environ.items() if not k.startswith("WYRD_")}
            clean.update(
                WYRD_CONFIG_HOME=home,
                WYRD_STARTUP_STATE_DIR=home,
                WYRD_SERVER_URL=fixture.base_url,
                WYRD_API_KEY=fixture.api_key,
            )
            if sys.argv[1:] == ["gateway"]:
                gateway(fixture, clean, Path(home))
            else:
                asyncio.run(local(fixture, clean))
