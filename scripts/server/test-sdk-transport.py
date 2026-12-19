"""Exercise actual SDK writes through a selected listener and observe alternate dials."""

import asyncio
import os
import socket
import ssl
import subprocess
import sys
import tempfile
from http.client import HTTPSConnection
from pathlib import Path
from time import sleep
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
        "wyrd-client",
        "--test",
        "integration",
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


def gateway(base_url: str, home: Path) -> None:
    """Check HTTP/2 and upstream TLS trust independently of SDK transport."""
    cert, key = home / "gateway.pem", home / "gateway.key"
    subprocess.run(
        [
            "openssl",
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=localhost",
            "-addext",
            "subjectAltName=IP:127.0.0.1",
            "-addext",
            "basicConstraints=critical,CA:FALSE",
            "-keyout",
            str(key),
            "-out",
            str(cert),
        ],
        check=True,
        stderr=subprocess.PIPE,
    )
    config = home / "Caddyfile"
    config.write_text(f"""{{
    admin off
    auto_https off
    servers {{
        protocols h1 h2
    }}
}}
https://127.0.0.1:18443 {{
    bind 127.0.0.1
    tls {cert} {key}
    reverse_proxy https://127.0.0.1:18445 {{
        transport http {{
            tls_trust_pool file {cert}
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
    reverse_proxy {base_url}
}}
""")
    ctx = ssl.create_default_context(cafile=str(cert))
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
                    context=ssl.create_default_context(cafile=str(cert)),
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
        finally:
            proxy.terminate()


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
                gateway(fixture.base_url, Path(home))
            else:
                asyncio.run(local(fixture, clean))
