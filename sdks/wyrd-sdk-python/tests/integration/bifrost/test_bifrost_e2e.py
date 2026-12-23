"""The one public Bifrost client: resolve, register, write, read back, and refuse.

Every client resolves the deployment's address and key from the environment
the session ``WyrdTestServer`` exports; each story writes its own fixed
``bifrost.datasets`` table.
"""

import asyncio
import json
import threading
import time
import urllib.error
import urllib.request
from collections.abc import Generator
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from itertools import pairwise
from pathlib import Path
from typing import Any

import pyarrow
import pytest
from pydantic import BaseModel, ValidationError
from wyrd import WyrdError
from wyrd.bifrost import AsyncBifrost, Bifrost, QueryTerminal, TableConfig
from wyrd.client import WyrdClient
from wyrd.testing import WyrdTestServer

from tests.integration.support import rooted

pytestmark = pytest.mark.integration


class Item(BaseModel):
    """The user columns of every story's caller-owned table."""

    id: int
    value: str


class Inference(BaseModel):
    """One served inference, read back through every result conversion."""

    call_id: int
    model: str
    tokens: int
    latency_ms: float
    status: str


INFERENCES = [
    Inference(call_id=1, model="opus", tokens=100, latency_ms=120.5, status="ok"),
    Inference(call_id=2, model="opus", tokens=300, latency_ms=240.0, status="ok"),
    Inference(call_id=3, model="haiku", tokens=50, latency_ms=30.0, status="error"),
]


class MistypedInference(BaseModel):
    """``call_id`` declared as a string, so every real row fails validation."""

    call_id: str


def items(bifrost: Bifrost, table: str) -> list[Item]:
    """Every row of ``table``, in id order."""
    return bifrost.sql(f"SELECT id, value FROM {table} ORDER BY id", model=Item)


@pytest.fixture(scope="module")
def inferences(wyrd_server: WyrdTestServer) -> str:
    """A published ``bifrost.datasets.inferences`` table holding ``INFERENCES``."""
    schema = Inference.model_json_schema()
    writer = Bifrost(TableConfig.from_json_schema("bifrost.datasets.inferences", schema))
    assert writer.register() == "created"
    for row in INFERENCES:
        writer.insert(row)
    writer.shutdown()
    # Publish the written rows to the Iceberg table the reads below query.
    wyrd_server.flush_bifrost()
    return "bifrost.datasets.inferences"


def test_omitted_transport_resolves_from_the_environment(
    wyrd_server: WyrdTestServer, bifrost: Bifrost
) -> None:
    writer = Bifrost(TableConfig(Item, "bifrost.datasets.resolved"))
    assert writer.register() == "created"
    writer.insert(Item(id=1, value="resolved"))
    writer.shutdown()
    wyrd_server.flush_bifrost()
    assert items(bifrost, "bifrost.datasets.resolved") == [Item(id=1, value="resolved")]


def test_no_resolvable_credential_raises(
    wyrd_server: WyrdTestServer, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    for name in ("WYRD_ACCESS_TOKEN", "WYRD_WORKLOAD_TOKEN", "WYRD_API_KEY"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setenv("WYRD_CONFIG_HOME", str(tmp_path))
    with pytest.raises(WyrdError) as raised:
        Bifrost.connect()
    assert raised.value.code == "WYRD_CLIENT_401_NO_CREDENTIALS"


def test_insert_without_an_active_table_refuses(wyrd_server: WyrdTestServer) -> None:
    with pytest.raises(WyrdError) as raised:
        Bifrost().insert(Item(id=1, value="nowhere"))
    assert raised.value.code == "WYRD_VALA_412_NO_ACTIVE_TABLE"


def test_register_insert_flush_and_read(wyrd_server: WyrdTestServer, bifrost: Bifrost) -> None:
    writer = Bifrost(TableConfig(Item, "bifrost.datasets.journey"))
    assert writer.register() == "created"
    assert writer.register() == "already_exists"
    table = writer.table
    assert table is not None
    resolved = table.resolved
    assert resolved is not None and resolved["table_uid"] and resolved["fingerprint"]
    writer.insert(Item(id=4, value="fourth"))
    writer.insert(Item(id=5, value="fifth"))
    writer.shutdown()
    wyrd_server.flush_bifrost()
    assert items(bifrost, "bifrost.datasets.journey") == [
        Item(id=4, value="fourth"),
        Item(id=5, value="fifth"),
    ]


def test_flush_lets_other_python_threads_run(wyrd_server: WyrdTestServer, bifrost: Bifrost) -> None:
    writer = Bifrost(TableConfig(Item, "bifrost.datasets.flush_threads"))
    assert writer.register() == "created"
    for id in range(100):
        writer.insert(Item(id=id, value="row"))
    writer.shutdown()
    ticks: list[float] = []
    stop = threading.Event()

    def tick() -> None:
        while not stop.is_set():
            ticks.append(time.monotonic())
            time.sleep(0)

    worker = threading.Thread(target=tick)
    worker.start()
    try:
        time.sleep(0.05)
        started = time.monotonic()
        wyrd_server.flush_bifrost()
        finished = time.monotonic()
    finally:
        stop.set()
        worker.join()

    # A flush holding the interpreter lock stalls the worker for its whole
    # window; one that releases it lets the worker run during it.
    edges = [started, *(at for at in ticks if started < at < finished), finished]
    assert max(b - a for a, b in pairwise(edges)) < 0.9 * (finished - started)
    assert len(items(bifrost, "bifrost.datasets.flush_threads")) == 100


def test_swapped_away_table_still_drains(wyrd_server: WyrdTestServer, bifrost: Bifrost) -> None:
    for table in ("bifrost.datasets.swap_from", "bifrost.datasets.swap_to"):
        assert Bifrost(TableConfig(Item, table)).register() == "created"
    writer = Bifrost(TableConfig(Item, "bifrost.datasets.swap_from"))
    writer.insert(Item(id=1, value="before"))
    writer.use_table_by_name("bifrost.datasets.swap_to")
    writer.insert(Item(id=2, value="after"))
    writer.shutdown()
    wyrd_server.flush_bifrost()
    assert items(bifrost, "bifrost.datasets.swap_from") == [Item(id=1, value="before")]
    assert items(bifrost, "bifrost.datasets.swap_to") == [Item(id=2, value="after")]


def test_sql_and_stream_return_the_same_rows(bifrost: Bifrost, inferences: str) -> None:
    query = f"SELECT call_id FROM {inferences} ORDER BY call_id"
    collected = bifrost.sql(query).to_arrow().column("call_id").to_pylist()
    streamed = [id for batch in bifrost.stream(query) for id in batch.column("call_id").to_pylist()]
    assert collected == streamed == [1, 2, 3]


def test_describe_binds_an_existing_table_without_restating_its_schema(
    wyrd_server: WyrdTestServer, bifrost: Bifrost
) -> None:
    assert Bifrost(TableConfig(Item, "bifrost.datasets.described")).register() == "created"
    described = TableConfig.describe("bifrost.datasets.described")
    assert described.arrow_schema.names == ["id", "value"]
    writer = Bifrost(described)
    writer.insert({"id": 6, "value": "described"})
    writer.shutdown()
    wyrd_server.flush_bifrost()
    assert items(bifrost, "bifrost.datasets.described") == [Item(id=6, value="described")]


@contextmanager
def holding_describe(
    upstream: str, path: str, arrived: threading.Event, release: threading.Event
) -> Generator[str]:
    """Proxy ``upstream`` until exit, holding the first ``GET path`` until ``release``."""
    held = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        def forward(self) -> None:
            if self.command == "GET" and self.path == path and held.acquire(blocking=False):
                arrived.set()
                release.wait()
            length = int(self.headers.get("content-length") or 0)
            request = urllib.request.Request(
                upstream + self.path,
                data=self.rfile.read(length) if length else None,
                headers={k: v for k, v in self.headers.items() if k.lower() != "host"},
                method=self.command,
            )
            try:
                response = urllib.request.urlopen(request)
                status = response.status
            except urllib.error.HTTPError as refused:
                response, status = refused, refused.code
            with response:
                body = response.read()
                self.send_response(status)
                for name, value in response.headers.items():
                    if name.lower() not in {"transfer-encoding", "connection", "content-length"}:
                        self.send_header(name, value)
                self.send_header("content-length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = forward

        def log_message(self, format: str, *args: object) -> None:
            """Keep per-request access lines out of the test output."""

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        yield f"http://127.0.0.1:{server.server_address[1]}"
    finally:
        release.set()
        server.shutdown()


class Renamed(BaseModel):
    """A declaration of ``Item``'s table with a column the table does not have."""

    id: int
    note: str


def test_a_binding_replaced_during_its_describe_stays_replaced(
    wyrd_server: WyrdTestServer, bifrost: Bifrost
) -> None:
    table = "bifrost.datasets.rebound"
    assert Bifrost(TableConfig(Item, table)).register() == "created"
    described = TableConfig.describe(table)
    arrived, release = threading.Event(), threading.Event()
    with holding_describe(
        wyrd_server.base_url,
        f"/v1/tenants/{wyrd_server.tenant_slug}/bifrost/tables/bifrost.datasets/rebound",
        arrived,
        release,
    ) as proxy:
        writer = Bifrost(
            TableConfig(Renamed, table),
            client=WyrdClient(
                server_url=proxy, grpc_url=wyrd_server.grpc_url, credential=wyrd_server.api_key
            ),
        )
        connecting = threading.Thread(target=writer.list_tables)
        connecting.start()
        assert arrived.wait(30)
        writer.use_table(described)
        release.set()
        connecting.join(30)
        assert not connecting.is_alive()

        bound = writer.table
        assert bound is not None
        assert bound.arrow_schema.names == ["id", "value"]
        writer.insert(Item(id=1, value="replacement"))
        writer.shutdown()
    wyrd_server.flush_bifrost()
    assert items(bifrost, table) == [Item(id=1, value="replacement")]


def test_uncorrelated_row_is_a_valid_write(wyrd_server: WyrdTestServer, bifrost: Bifrost) -> None:
    writer = Bifrost(TableConfig(Item, "bifrost.datasets.uncorrelated"))
    assert writer.register() == "created"
    writer.insert(Item(id=8, value="uncorrelated"))
    writer.shutdown()
    wyrd_server.flush_bifrost()
    assert items(bifrost, "bifrost.datasets.uncorrelated") == [Item(id=8, value="uncorrelated")]


def test_negative_bad_card_uid_raises(wyrd_server: WyrdTestServer) -> None:
    writer = Bifrost(TableConfig(Item, "bifrost.datasets.bad_card_uid"))
    with pytest.raises(WyrdError) as raised:
        writer.insert(Item(id=1, value="bad"), {"subject_card_uid": "not-a-uid"})
    assert raised.value.code == "WYRD_SPEC_400_VALIDATION"


def test_negative_empty_permissions_denied_rbac_on_write(
    wyrd_server: WyrdTestServer, bifrost: Bifrost
) -> None:
    assert Bifrost(TableConfig(Item, "bifrost.datasets.denied")).register() == "created"
    denied = Bifrost(
        TableConfig(Item, "bifrost.datasets.denied"),
        client=WyrdClient(
            credential=wyrd_server.bootstrap_service([], name="bifrost-write-denied")
        ),
    )
    with pytest.raises(WyrdError) as raised:
        denied.insert(Item(id=999, value="denied"))
    assert raised.value.code == "WYRD_PERMISSION_403_DENIED_RBAC"
    with pytest.raises(WyrdError) as unbound:
        denied.insert(Item(id=1000, value="denied"))
    assert unbound.value.code == "WYRD_VALA_412_NO_ACTIVE_TABLE"
    denied.shutdown()
    wyrd_server.flush_bifrost()
    assert items(bifrost, "bifrost.datasets.denied") == []


def test_registering_a_different_schema_on_one_name_conflicts(wyrd_server: WyrdTestServer) -> None:
    assert Bifrost(TableConfig(Item, "bifrost.datasets.conflict")).register() == "created"
    conflicting = Bifrost(TableConfig(Inference, "bifrost.datasets.conflict"))
    with pytest.raises(WyrdError) as raised:
        conflicting.register()
    assert raised.value.code == "WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH"
    table = conflicting.table
    assert table is not None
    assert table.resolved is None


def test_compaction_target_registers_describes_and_conflicts(wyrd_server: WyrdTestServer) -> None:
    table, target = "bifrost.datasets.compaction_target", 256 * 1024 * 1024

    def writer(target_bytes: int | None) -> Bifrost:
        return Bifrost(TableConfig(Item, table, compaction_target_file_size_bytes=target_bytes))

    assert writer(target).register() == "created"
    assert writer(target).register() == "already_exists"
    assert writer(None).register() == "already_exists"
    with pytest.raises(WyrdError) as raised:
        writer(target * 2).register()
    assert raised.value.code == "WYRD_VALA_409_BIFROST_COMPACTION_TARGET_MISMATCH"
    assert TableConfig.describe(table).compaction_target_file_size_bytes == target


def test_compaction_type_registers_describes_and_conflicts(wyrd_server: WyrdTestServer) -> None:
    table = "bifrost.datasets.compaction_type"

    def writer(compaction_type: str | None) -> Bifrost:
        return Bifrost(TableConfig(Item, table, compaction_type=compaction_type))

    assert writer("small-files").register() == "created"
    assert writer("small-files").register() == "already_exists"
    assert writer(None).register() == "already_exists"
    with pytest.raises(WyrdError) as raised:
        writer("full").register()
    assert raised.value.code == "WYRD_VALA_409_BIFROST_COMPACTION_TYPE_MISMATCH"
    assert TableConfig.describe(table).compaction_type == "small-files"


@pytest.mark.parametrize(
    "query",
    [
        pytest.param("DELETE FROM bifrost.datasets.inferences", id="non-select"),
        pytest.param(f"SELECT 1 -- {'x' * 64 * 1024}", id="oversized"),
        pytest.param("SELECT FROM", id="invalid"),
    ],
)
def test_query_outside_the_read_floor_is_refused(bifrost: Bifrost, query: str) -> None:
    with pytest.raises(WyrdError) as raised:
        bifrost.sql(query)
    assert raised.value.code == "WYRD_VALA_400_QUERY_INVALID_SQL"


def test_read_back_as_arrow_pandas_and_polars(bifrost: Bifrost, inferences: str) -> None:
    result = bifrost.sql(
        f"SELECT call_id, model, tokens, latency_ms, status FROM {inferences} ORDER BY call_id"
    )
    expected = [row.model_dump() for row in INFERENCES]
    assert result.to_arrow().to_pylist() == expected
    assert result.to_pandas().to_dict(orient="records") == expected
    assert result.to_polars().to_dicts() == expected
    assert result.num_rows == len(result) == len(INFERENCES)
    assert result.schema.names == ["call_id", "model", "tokens", "latency_ms", "status"]
    assert pyarrow.Table.from_batches(result.batches, result.schema).to_pylist() == expected


def test_sql_returns_model_instances_when_a_model_is_supplied(
    bifrost: Bifrost, inferences: str
) -> None:
    select = f"SELECT call_id, model, tokens, latency_ms, status FROM {inferences} ORDER BY call_id"

    async def read_async() -> list[Inference]:
        return await AsyncBifrost().sql(select, model=Inference)

    assert bifrost.sql(select, model=Inference) == INFERENCES
    assert asyncio.run(read_async()) == INFERENCES
    assert bifrost.sql(f"{select} LIMIT 0", model=Inference) == []
    with pytest.raises(ValidationError):
        bifrost.sql(f"SELECT call_id FROM {inferences}", model=MistypedInference)


def test_delegated_client_reads_as_a_and_cannot_write_with_b_authority(
    wyrd_server: WyrdTestServer, bifrost: Bifrost
) -> None:
    assert Bifrost(TableConfig(Item, "bifrost.datasets.delegated")).register() == "created"
    a_key = wyrd_server.scoped_api_key("delegating_reader", ["bifrost_query:read"])
    b_key = wyrd_server.scoped_api_key(
        "delegated_writer", ["bifrost_query:read", "bifrost_record:write", "bifrost_table:read"]
    )
    service_b = rooted(b_key, "delegated_writer")
    as_a = Bifrost(client=service_b.on_behalf_of(WyrdClient(credential=a_key).access_token()))
    batch = pyarrow.RecordBatch.from_pylist(
        [{"id": 1, "value": "as-a"}],
        schema=pyarrow.schema(
            [
                pyarrow.field("id", pyarrow.int64(), False),
                pyarrow.field("value", pyarrow.string(), False),
            ]
        ),
    )

    assert items(as_a, "bifrost.datasets.delegated") == []
    with pytest.raises(WyrdError) as raised:
        as_a.write_batch("bifrost.datasets.delegated", batch)
    assert raised.value.code == "WYRD_PERMISSION_403_DENIED_RBAC"
    Bifrost(client=service_b).write_batch("bifrost.datasets.delegated", batch)
    wyrd_server.flush_bifrost()
    assert items(bifrost, "bifrost.datasets.delegated") == [Item(id=1, value="as-a")]


class AttributedRow(BaseModel):
    """One row read back with the subject and actor Wyrd stamped on it."""

    id: int
    sub_principal_id: str
    act_principal_id: str


@pytest.mark.parametrize("column", ["sub_principal_id", "act_principal_id"])
def test_subject_actor_rows_and_reserved_columns(
    wyrd_server: WyrdTestServer, bifrost: Bifrost, column: str
) -> None:
    table = f"bifrost.datasets.attributed_{column}"
    permissions: list[str | dict[str, object]] = [
        "bifrost_query:read",
        "bifrost_record:write",
        "bifrost_table:read",
    ]
    a = WyrdClient(credential=wyrd_server.scoped_api_key(f"subject_{column}", permissions))
    b = rooted(wyrd_server.scoped_api_key(f"actor_{column}", permissions), f"actor_{column}")
    config = TableConfig(Item, table)
    assert Bifrost(config).register() == "created"

    for id, client in [(1, a), (2, b.on_behalf_of(a.access_token())), (3, b)]:
        writer = Bifrost(config, client=client)
        writer.insert(Item(id=id, value="attributed"))
        with pytest.raises(WyrdError) as spoofed:
            writer.insert({"id": 4, "value": "spoofed", column: "someone-else"})
        assert spoofed.value.code == "WYRD_VALA_400_BIFROST_RESERVED_COLUMN"
        writer.shutdown()
    wyrd_server.flush_bifrost()

    direct, delegated, actor = bifrost.sql(
        f"SELECT id, sub_principal_id, act_principal_id FROM {table} ORDER BY id",
        model=AttributedRow,
    )
    assert direct.sub_principal_id == direct.act_principal_id
    assert (delegated.sub_principal_id, delegated.act_principal_id) == (
        direct.sub_principal_id,
        actor.act_principal_id,
    )
    assert actor.sub_principal_id == actor.act_principal_id != direct.sub_principal_id
    with pytest.raises(WyrdError) as declared:
        TableConfig.from_json_schema(
            "bifrost.datasets.spoofed",
            {"type": "object", "properties": {column: {"type": "string"}}},
        )
    assert declared.value.code == "WYRD_VALA_400_BIFROST_RESERVED_COLUMN"


def test_async_stream_yields_arrow_batches_and_a_terminal(inferences: str) -> None:
    async def stream() -> tuple[list[pyarrow.RecordBatch], QueryTerminal | None]:
        batches = await AsyncBifrost().stream(f"SELECT call_id FROM {inferences} ORDER BY call_id")
        return [batch async for batch in batches], batches.terminal

    batches, terminal = asyncio.run(stream())
    assert [id for batch in batches for id in batch.column("call_id").to_pylist()] == [1, 2, 3]
    assert terminal is not None
    assert (terminal.outcome, terminal.row_count) == ("success", 3)


@pytest.mark.parametrize("deadline_ms", [0, 2**32])
def test_out_of_range_deadline_is_refused(wyrd_server: WyrdTestServer, deadline_ms: int) -> None:
    async def stream() -> None:
        await AsyncBifrost().stream("SELECT 1", deadline_ms=deadline_ms)

    with pytest.raises(WyrdError) as raised:
        asyncio.run(stream())
    assert raised.value.code == "WYRD_VALA_400_QUERY_INVALID_SQL"


def reopened(bifrost: Bifrost, request_id: str) -> dict[str, Any]:
    """The recorded profile of ``request_id``, once its history write lands."""
    deadline = time.monotonic() + 30
    while True:
        try:
            return bifrost.profile(request_id)["profile"]
        except WyrdError as error:
            if error.code != "WYRD_VALA_404_QUERY_PROFILE_NOT_FOUND" or time.monotonic() > deadline:
                raise
            time.sleep(0.2)


def test_profiled_sql_reports_and_reopens_its_own_execution(
    wyrd_server: WyrdTestServer, bifrost: Bifrost, inferences: str
) -> None:
    query = (
        f"SELECT model, SUM(tokens) AS tokens FROM {inferences}"
        " WHERE status = $1 AND model <> $2 GROUP BY model"
    )
    binds = ["ok", "secret_bind_value"]

    plain = bifrost.sql(query, binds)
    profiled = bifrost.sql(query, binds, profile=True)

    assert plain.terminal.profile is None
    assert (
        profiled.to_arrow().to_pylist()
        == plain.to_arrow().to_pylist()
        == [{"model": "opus", "tokens": 400}]
    )
    profile = profiled.terminal.profile
    assert profile is not None
    assert profile["outcome"] == "success"
    assert profile["coverage"]["metrics"] == "complete"
    assert any(
        node["operator"] in {"AggregateExec", "VortexAggregateExec", "FusedDictGroupExec"}
        for node in profile["nodes"]
    )
    assert "secret_bind_value" not in json.dumps(profile)
    assert reopened(bifrost, profile["request_id"]) == profile

    stranger = Bifrost(
        client=WyrdClient(
            credential=wyrd_server.scoped_api_key("profile_stranger", ["bifrost_query:read"])
        )
    )
    with pytest.raises(WyrdError) as refused:
        stranger.profile(profile["request_id"])
    assert refused.value.code == "WYRD_VALA_403_QUERY_PROFILE_FORBIDDEN"
    with pytest.raises(WyrdError) as missing:
        bifrost.profile("00000000-0000-7000-8000-000000000000")
    assert missing.value.code == "WYRD_VALA_404_QUERY_PROFILE_NOT_FOUND"
