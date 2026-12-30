"""A Service judges its components' behavior with ``run.observe.verify`` and ``submit``.

The ``assistant`` Service binds the ``answer-check`` assertion and the
``answer-judged`` Agent check to its ``agent``, and the scheduled
``latency-drift`` window Verifier to its ``model``. Only ``verifier:run`` on
the named Verifier authorizes a verify; the local model provider stands in
for the judge and agrees with every answer, citing it.
"""

from __future__ import annotations

import json
import secrets
import time
from concurrent.futures import Future, ThreadPoolExecutor
from pathlib import Path

import httpx
import pytest
from opentelemetry import trace
from opentelemetry.sdk.trace import TracerProvider
from wyrd import WyrdError, verify
from wyrd.auth import Principals
from wyrd.bifrost import Bifrost
from wyrd.cards import Cards
from wyrd.client import WyrdClient
from wyrd.gateway_admin import Gateway
from wyrd.operators import OperatorConnections
from wyrd.state import WyrdState
from wyrd.testing import MIN_SCRIBE_OUTBOX_CAPACITY, WyrdTestServer

from ..upstream import Receiver
from .conftest import registered_assistant, serving
from .support import (
    BASELINE_TIMEOUT_SECONDS,
    FRAME_CLAIM,
    LIVE_REVIEW,
    UNBADGED,
    Count,
    Retained,
    ancestry,
    binding_ids,
    binding_status,
    client_of,
    declare,
    details,
    group_binding,
    group_execution,
    hydrated,
    pull,
    runtime_account,
    service_key,
    timeline,
)

pytestmark = pytest.mark.integration

WAIT_SECONDS = 90.0
"""How long a test waits for a queued execution."""

DENIED = "WYRD_PERMISSION_403_DENIED_RBAC"

CALLS = "/v1/chat/completions"
"""The local model provider's route every judge call reaches."""


def verifier_run(cards: Cards, verifier: str) -> dict[str, object]:
    """The ``verifier:run`` grant on exactly the registered ``verifier``."""
    uid = declare(cards, f"cards/verify_in_real_time/{verifier}.yaml")[verifier].uid
    return {
        "resource": "verifier",
        "action": "run",
        "scope": {"card": {"version": {"kind": "Verifier", "name": verifier, "uid": str(uid)}}},
    }


def principal(service: str = "assistant") -> str:
    """The ``service`` principal id; ``assistant``'s is the one most judgments here are requested as."""
    return runtime_account(service)[0]


def result_with_its_judge_calls(
    bifrost: Bifrost, execution_id: str, run_id: str | None, call_id: str | None = None
) -> list[dict]:
    """The result ``execution_id`` wrote beside the judge calls it joins on its Card.

    Calls are narrowed to ``run_id``, or to ``call_id`` for a judgment without
    a Run, so other stories' calls on the same Card do not join.
    """
    on, value = ("c.run_id", run_id) if call_id is None else ("c.call_id", call_id)
    return (
        bifrost.sql(
            "SELECT r.sub_principal_id AS result_subject, r.act_principal_id AS result_actor, "
            "r.run_id AS result_run, c.sub_principal_id AS call_subject, "
            "c.act_principal_id AS call_actor, c.run_id AS call_run "
            "FROM bifrost.verification.executions r "
            "JOIN bifrost.gateway.calls c ON c.subject_card_uid = r.subject_card_uid "
            f"WHERE r.execution_id = $1 AND {on} = $2",
            [execution_id, value],
        )
        .to_arrow()
        .to_pylist()
    )


def assert_called_as_system(joined: list[dict], caller: str, run_id: str | None) -> None:
    """Assert one result and judge call, both for ``caller``: the verify by ``caller``, the call by SYSTEM."""
    [row] = joined
    assert (row["result_subject"], row["call_subject"], row["result_run"], row["call_run"]) == (
        caller,
        caller,
        run_id,
        run_id,
    ), row
    assert row["result_actor"] == caller, "the caller performs its direct verify"
    assert row["call_actor"] not in (None, caller), "SYSTEM performs the judgment"


def verify_over_http(server: WyrdTestServer, cards: Cards, traceparent: str) -> str:
    """Judge ``yes`` with ``answer-judged`` over plain HTTP as the Service, with no Run.

    Returns the result's ``execution_id``.
    """
    registered = declare(cards, "cards/verify_in_real_time/assistant.yaml")
    token = WyrdClient(
        credential=service_key("assistant"), workload_uid=str(registered["assistant"].uid)
    ).access_token()
    response = httpx.post(
        f"{server.base_url}/v1/tenants/{server.tenant_slug}/verification/execute",
        headers={"x-wyrd-access-token": f"Bearer {token}", "traceparent": traceparent},
        json={
            "verifier_card_uid": str(registered["answer-judged"].uid),
            "card_uid": str(registered["assistant-agent"].uid),
            "inputs": {"answer": {"kind": "json", "value": "yes"}},
        },
        timeout=60,
    )
    result = response.json()
    assert response.status_code == 200, result
    assert result["outcome"]["verdict"] == "passed", result
    return result["execution_id"]


def test_agent_answer_passes_its_verifier(
    assistant: WyrdState, wyrd_server: WyrdTestServer
) -> None:
    run = assistant.run("agent")

    result = run.observe.verify("answer-check", "yes")

    assert result.verdict == "passed"
    assert result.verifier.name == "answer-check"
    assert result.subject == assistant.card_ref("agent")
    assert result.run_id == run.run_id
    [requirement] = result.requirements
    assert (requirement["id"], requirement["outcome"]) == ("says-yes", "passed")
    wyrd_server.flush_bifrost()
    resumed = verify.Execution.connect(result.execution_id, client_of(wyrd_server)).wait(
        WAIT_SECONDS
    )
    assert (resumed.execution_id, resumed.verdict, resumed.requirements) == (
        result.execution_id,
        result.verdict,
        result.requirements,
    )


def test_agent_answer_fails_its_verifier(assistant: WyrdState) -> None:
    result = assistant.run("agent").observe.verify("answer-check", "no")

    assert result.verdict == "failed"
    [requirement] = result.requirements
    assert (requirement["outcome"], requirement["actual"]) == ("failed", "no")


def test_judged_answer_passes_the_agent_check(assistant: WyrdState, receiver: Receiver) -> None:
    asked = len(receiver.to(CALLS))

    result = assistant.run("agent").observe.verify("answer-judged", "yes")

    assert result.verdict == "passed"
    [requirement] = result.requirements
    assert requirement["outcome"] == "passed"
    assert requirement["citations"] == [{"slot": "answer", "locator": {"json_pointer": ""}}]
    [described] = details(result.execution_id)["outcome"]["requirements"]
    assert described["provenance"]["kind"] == "agent"
    assert described["provenance"]["agent"]["name"] == "judge-agent"
    [judged] = receiver.to(CALLS)[asked:]
    assert "Claim: The answer agrees with the customer" in str(judged.body), judged.body


def test_judge_call_is_attributed_to_the_run_and_card(
    assistant: WyrdState, wyrd_server: WyrdTestServer, bifrost: Bifrost, metadata_capture: None
) -> None:
    run = assistant.run("agent")
    result = run.observe.verify("answer-judged", "yes")
    wyrd_server.flush_bifrost()

    caller = principal()
    calls = (
        bifrost.sql(
            "SELECT sub_principal_id, act_principal_id, subject_card_uid FROM bifrost.gateway.calls "
            "WHERE run_id = $1",
            [run.run_id],
        )
        .to_arrow()
        .to_pylist()
    )
    [call] = calls
    assert (call["sub_principal_id"], call["subject_card_uid"]) == (caller, str(result.subject.uid))
    assert call["act_principal_id"] not in (None, caller)
    assert_called_as_system(
        result_with_its_judge_calls(bifrost, result.execution_id, run.run_id), caller, run.run_id
    )


def test_judge_call_without_a_run_joins_the_callers_trace_attributed_to_the_card(
    assistant_bundle: Path,
    wyrd_server: WyrdTestServer,
    cards: Cards,
    bifrost: Bifrost,
    metadata_capture: None,
) -> None:
    trace_id, span_id = secrets.token_hex(16), secrets.token_hex(8)

    execution_id = verify_over_http(wyrd_server, cards, f"00-{trace_id}-{span_id}-01")

    spans = timeline(wyrd_server, trace_id)
    [attempt] = [span for span in spans if span["scope"]["name"] == "wyrd.gateway"]
    assert ancestry(spans, attempt)[-1].get("parent_span_id") == span_id, spans
    call_id = attempt["attributes"]["gateway_call_id"]
    [call] = (
        bifrost.sql(
            "SELECT sub_principal_id, run_id, subject_card_uid FROM bifrost.gateway.calls WHERE call_id = $1",
            [call_id],
        )
        .to_arrow()
        .to_pylist()
    )
    caller = principal()
    agent = declare(cards, "cards/verify_in_real_time/assistant.yaml")["assistant-agent"]
    assert (call["sub_principal_id"], call["run_id"], call["subject_card_uid"]) == (
        caller,
        None,
        str(agent.uid),
    )
    assert_called_as_system(
        result_with_its_judge_calls(bifrost, execution_id, None, call_id), caller, None
    )


def test_traced_sdk_verify_joins_the_callers_trace(
    assistant: WyrdState, wyrd_server: WyrdTestServer, metadata_capture: None
) -> None:
    tracer = TracerProvider().get_tracer("journey")
    with tracer.start_as_current_span("caller") as caller:
        assistant.run("agent").observe.verify("answer-judged", "yes")

    context = caller.get_span_context()
    spans = timeline(wyrd_server, format(context.trace_id, "032x"))
    attempts = [span for span in spans if span["scope"]["name"] == "wyrd.gateway"]
    assert len(attempts) == 1, spans
    assert ancestry(spans, attempts[0])[-1].get("parent_span_id") == format(
        context.span_id, "016x"
    ), [(span["name"], span["span_id"], span.get("parent_span_id")) for span in spans]


def test_traced_sdk_submit_links_its_attempt_to_the_callers_trace(
    assistant: WyrdState, wyrd_server: WyrdTestServer, metadata_capture: None
) -> None:
    tracer = TracerProvider().get_tracer("journey")
    with tracer.start_as_current_span("caller") as caller:
        execution = assistant.run("agent").observe.submit("answer-judged", "yes")
    assert isinstance(execution, verify.Execution)
    execution.wait(WAIT_SECONDS)

    trace_id = format(caller.get_span_context().trace_id, "032x")
    spans = timeline(wyrd_server, trace_id)
    [attempt] = [span for span in spans if span["name"] == "verification.attempt"]
    assert attempt["trace_id"] != trace_id, attempt
    assert [link["trace_id"] for link in attempt["links"]] == [trace_id], attempt
    judged = [span for span in spans if span["scope"]["name"] == "wyrd.gateway"]
    assert len(judged) == 1, spans
    assert ancestry(spans, judged[0])[-1]["span_id"] == attempt["span_id"], [
        (span["name"], span["trace_id"], span["span_id"], span.get("parent_span_id"))
        for span in spans
    ]


def test_malformed_traceparent_is_ignored_by_the_judge_call(
    assistant_bundle: Path,
    wyrd_server: WyrdTestServer,
    cards: Cards,
    receiver: Receiver,
    metadata_capture: None,
) -> None:
    trace_id = secrets.token_hex(16)
    asked = len(receiver.to(CALLS))

    verify_over_http(wyrd_server, cards, f"00-{trace_id}-{secrets.token_hex(8)}")

    assert len(receiver.to(CALLS)) == asked + 1
    assert timeline(wyrd_server, trace_id) == [], "nothing joined the caller's trace"


def test_sdk_requests_carry_the_active_trace(wyrd_server: WyrdTestServer) -> None:
    gateway = Gateway(client_of(wyrd_server))
    tracer = TracerProvider().get_tracer("journey")
    with tracer.start_as_current_span("caller") as caller:
        gateway.capture_policy()

    context = caller.get_span_context()
    spans = timeline(wyrd_server, format(context.trace_id, "032x"))
    assert [
        span["name"]
        for span in spans
        if span.get("parent_span_id") == format(context.span_id, "016x")
    ] == ["request"], [
        (span["name"], span["span_id"], span.get("parent_span_id")) for span in spans
    ]


def test_submitted_answer_is_judged_in_the_background_and_resumes_by_id(
    assistant: WyrdState, assistant_key: str
) -> None:
    run = assistant.run("agent")

    execution = run.observe.submit("answer-check", "no")
    assert isinstance(execution, verify.Execution)
    waited = execution.wait(WAIT_SECONDS)
    service = WyrdClient(credential=assistant_key, workload_uid=str(assistant.root_ref.uid))
    resumed = verify.Execution.connect(execution.id, service).wait(WAIT_SECONDS)

    assert waited.verdict == "failed"
    assert waited.execution_id == execution.id
    assert waited.run_id == run.run_id
    assert (resumed.execution_id, resumed.verdict, resumed.requirements) == (
        waited.execution_id,
        waited.verdict,
        waited.requirements,
    )


def test_another_tenant_cannot_resume_an_execution(
    assistant: WyrdState, wyrd_server: WyrdTestServer, other_tenant: str
) -> None:
    execution = assistant.run("agent").observe.submit("answer-check", "yes")
    assert isinstance(execution, verify.Execution)
    execution.wait(WAIT_SECONDS)
    foreign = wyrd_server.bootstrap_service_in_tenant(other_tenant, ["admin"], name="other-resumer")

    with pytest.raises(WyrdError) as refused:
        verify.Execution.connect(execution.id, WyrdClient(credential=foreign)).wait(2.0)
    assert refused.value.code == "WYRD_SDK_504_VERIFICATION_WAIT_TIMEOUT"


def test_window_verifier_records_samples_and_refuses_verify(assistant: WyrdState) -> None:
    assistant.start_bifrost()
    observe = assistant.run("model").observe

    with pytest.raises(WyrdError) as refused:
        observe.verify("latency-drift", {"latency": 12.5})
    submitted = observe.submit("latency-drift", {"latency": 12.5})
    assistant.shutdown()

    assert refused.value.code == "WYRD_VERIFICATION_422_INPUT_UNSUPPORTED"
    assert isinstance(submitted, verify.Recorded)


def test_unfitted_baseline_is_skipped_on_schedule(
    unfitted_assistant: WyrdState, wyrd_server: WyrdTestServer, cards: Cards
) -> None:
    unfitted_assistant.start_bifrost()
    observe = unfitted_assistant.run("model").observe
    for _ in range(5):
        observe.submit("tier-drift", "gold")
    unfitted_assistant.shutdown()
    [binding_id] = binding_ids(cards, unfitted_assistant.root_ref)
    wyrd_server.make_binding_due(binding_id)
    due = binding_status(wyrd_server, binding_id)["next_run_at"]

    deadline = time.monotonic() + BASELINE_TIMEOUT_SECONDS
    while (status := binding_status(wyrd_server, binding_id))["next_run_at"] == due:
        assert time.monotonic() < deadline, "the due occurrence was not scheduled"
        time.sleep(0.5)

    assert status["readiness"] == "baseline_not_ready"
    assert status.get("last_execution_id") is None


def test_unbound_verifier_fails_locally(assistant: WyrdState) -> None:
    with pytest.raises(WyrdError) as raised:
        assistant.run("agent").observe.verify("not-bound-here", "yes")
    assert raised.value.code == "WYRD_SDK_404_UNKNOWN_VERIFIER"


def test_input_that_does_not_fit_its_slot_fails_locally(assistant: WyrdState) -> None:
    observe = assistant.run("agent").observe
    with pytest.raises(WyrdError) as unknown:
        observe.verify("answer-check", reply="yes")
    with pytest.raises(WyrdError) as file:
        observe.verify("answer-check", answer=verify.File(b"yes"))
    assert unknown.value.code == file.value.code == "WYRD_VERIFICATION_400_INPUT_INVALID"


def test_caller_without_the_verifier_grant_is_refused(
    assistant_bundle: Path, wyrd_server: WyrdTestServer, cards: Cards
) -> None:
    operators_only = wyrd_server.scoped_api_key("py_operators_only", ["destinations:invoke"])
    other = wyrd_server.scoped_api_key("py_other_verifier", [verifier_run(cards, "answer-judged")])
    for key in [operators_only, other]:
        state = hydrated(assistant_bundle, WyrdClient(credential=key))
        with pytest.raises(WyrdError) as raised:
            state.run("agent").observe.verify("answer-check", "yes")
        assert raised.value.code == DENIED


def test_retired_verification_contracts_are_refused(
    assistant_bundle: Path, wyrd_server: WyrdTestServer, bifrost: Bifrost
) -> None:
    for action in ["run", "invoke"]:
        stale = wyrd_server.scoped_api_key(
            f"py_evals_{action}", [{"resource": "evals", "action": action, "scope": "all"}]
        )
        state = hydrated(assistant_bundle, WyrdClient(credential=stale))
        with pytest.raises(WyrdError) as raised:
            state.run("agent").observe.verify("answer-check", "yes")
        assert raised.value.code == "WYRD_PERMISSION_500_ROLE_CORRUPT", action

    assert all(table["namespace"] != "bifrost.eval" for table in bifrost.list_tables())

    def refusals(namespace: str, name: str) -> list[str]:
        codes = []
        for call in (
            lambda: bifrost.sql(f"SELECT * FROM {namespace}.{name}"),
            lambda: bifrost.describe_table(namespace, name),
            lambda: Bifrost().use_table_by_name(f"{namespace}.{name}"),
        ):
            with pytest.raises(WyrdError) as raised:
                call()
            codes.append(raised.value.code)
        return codes

    for name in ["result_items", "observations"]:
        assert refusals("bifrost.eval", name) == refusals("bifrost.absent", name), name
    bifrost.sql("SELECT COUNT(*) AS n FROM bifrost.verification.executions")


def test_exact_verifier_grant_verifies_only_that_verifier(
    assistant_bundle: Path, wyrd_server: WyrdTestServer, cards: Cards
) -> None:
    key = wyrd_server.scoped_api_key("py_exact_verifier", [verifier_run(cards, "answer-check")])
    run = hydrated(assistant_bundle, WyrdClient(credential=key)).run("agent")
    assert run.observe.verify("answer-check", "yes").verdict == "passed"
    with pytest.raises(WyrdError) as raised:
        run.observe.verify("answer-judged", "yes")
    assert raised.value.code == DENIED


def test_another_tenant_cannot_verify_the_assistant(
    assistant_bundle: Path, wyrd_server: WyrdTestServer, other_tenant: str
) -> None:
    other = wyrd_server.bootstrap_service_in_tenant(other_tenant, ["admin"], name="other-service")
    run = hydrated(assistant_bundle, WyrdClient(credential=other)).run("agent")
    for verifier in ["answer-check", "answer-judged"]:
        with pytest.raises(WyrdError) as raised:
            run.observe.verify(verifier, "yes")
        assert raised.value.code == "WYRD_AUTH_401_WORKLOAD_UID_REFUSED"


def enqueue_response(
    server: WyrdTestServer, client: WyrdClient, idempotency_key: str, body: dict
) -> httpx.Response:
    """Enqueue ``body`` over plain HTTP as ``client`` with ``idempotency_key``."""
    return httpx.post(
        f"{server.base_url}/v1/tenants/{server.tenant_slug}/verification/enqueue",
        headers={
            "x-wyrd-access-token": f"Bearer {client.access_token()}",
            "idempotency-key": idempotency_key,
        },
        json=body,
        timeout=60,
    )


def enqueue_over_http(
    server: WyrdTestServer, client: WyrdClient, idempotency_key: str, body: dict
) -> str:
    """Enqueue ``body`` over plain HTTP as ``client`` with ``idempotency_key``; return the execution."""
    response = enqueue_response(server, client, idempotency_key, body)
    accepted = response.json()
    assert response.status_code == 202, accepted
    return accepted["execution_id"]


def test_grouped_support_resumes(wyrd_server: WyrdTestServer, cards: Cards, tmp_path: Path) -> None:
    registered = declare(cards, "cards/verify_in_real_time/support.yaml")
    bundle = pull(cards, "support", tmp_path)
    key = service_key("support")
    binding_id = group_binding(wyrd_server, cards, registered["support"])
    state = WyrdState.from_path(bundle, WyrdClient(credential=key))
    state.start_bifrost()
    group = f"conv-{secrets.token_hex(4)}"
    turns = [{"turn": turn, "answer": f"answer {turn}"} for turn in range(1, 7)]
    first = state.run("agent")
    for turn in turns[:3]:
        first.observe.verify("turn-check", turn=turn, group_id=group)
    resumed = state.run("agent")
    resumed.observe.verify("turn-check", turns[3], group_id=group)
    queued = resumed.observe.submit("turn-check", turns[4], group_id=group)
    assert isinstance(queued, verify.Execution)
    queued.wait(WAIT_SECONDS)

    def body(turn: dict) -> dict:
        return {
            "verifier_card_uid": str(registered["turn-check"].uid),
            "card_uid": str(registered["assistant-agent"].uid),
            "group_id": group,
            "inputs": {"turn": {"kind": "json", "value": turn}},
        }

    idempotency_key = f"support-turn-{group}"
    service = WyrdClient(credential=key, workload_uid=str(registered["support"].uid))
    replayed = enqueue_over_http(wyrd_server, service, idempotency_key, body(turns[5]))
    assert enqueue_over_http(wyrd_server, service, idempotency_key, body(turns[5])) == replayed
    admin = client_of(wyrd_server)
    verify.Execution.connect(replayed, admin).wait(WAIT_SECONDS)
    # A WyrdState would carry its Service root for the administrator too, so
    # the ownerless turn is the administrator's rootless enqueue.
    ownerless = enqueue_over_http(
        wyrd_server, admin, f"support-ownerless-{group}", body({"answer": ""})
    )
    verify.Execution.connect(ownerless, admin).wait(WAIT_SECONDS)
    other = wyrd_server.scoped_api_key("py_group_other", [verifier_run(cards, "answer-check")])
    with pytest.raises(WyrdError) as denied:
        WyrdState.from_path(bundle, WyrdClient(credential=other)).run("agent").observe.verify(
            "turn-check", {"answer": ""}, group_id=group
        )
    assert denied.value.code == DENIED
    state.shutdown()

    judged = group_execution(wyrd_server, binding_id, WAIT_SECONDS)

    assert (judged["group_id"], judged["owner_card_uid"]) == (group, str(registered["support"].uid))
    sources = judged["group"]["sources"]
    listed = sources["turns"]["execution_ids"]
    assert len(listed) == 6 and listed[5] == replayed, "six turns, the replay once"
    assert sources["answered"]["execution_ids"] == listed, "each turn's outcome aligns"
    outcome = judged["result"]["outcome"]
    evidence = details(judged["execution_id"])["outcome"]["evidence"]
    assert evidence["turns"] == {"kind": "json", "value": turns}
    assert evidence["answered"] == {"kind": "json", "value": ["passed"] * 6}
    assert outcome["verdict"] == "passed"
    assert binding_status(wyrd_server, binding_id)["last_execution_id"] == judged["execution_id"]
    # A conflicting replay is refused once the queue decides it; it is sent
    # to its own group so the conversation above keeps its six turns.
    conflicting = {**body({"answer": ""}), "group_id": f"{group}-conflict"}
    conflicted = enqueue_response(wyrd_server, service, idempotency_key, conflicting)
    assert conflicted.status_code == 409, conflicted.text
    assert conflicted.json()["code"] == "WYRD_REGISTRY_409_IDEMPOTENCY_CONFLICT"
    with pytest.raises(WyrdError) as refused:
        declare(cards, "cards/verify_in_real_time/support-unsourced.yaml")
    assert refused.value.code == "WYRD_SPEC_400_TRIGGER_ACTIVATION_MISMATCH"
    assert "verified_by[0].runs_on" in str(refused.value)


def test_grouped_refund_changes_verdict(
    wyrd_server: WyrdTestServer, cards: Cards, receiver: Receiver, tmp_path: Path
) -> None:
    admin = client_of(wyrd_server)
    OperatorConnections(admin).create(
        {
            "provider": "http",
            "name": "refund-hooks",
            "origin": receiver.url,
            "auth": {"scheme": "bearer", "token": "refund-hook-token"},
        }
    )
    registered = declare(cards, "cards/verify_in_real_time/refund.yaml")
    bundle = pull(cards, "refund", tmp_path)
    binding_id = group_binding(wyrd_server, cards, registered["refund"])
    state = WyrdState.from_path(bundle, WyrdClient(credential=service_key("refund")))
    state.start_bifrost()
    group = f"order-{secrets.token_hex(4)}"

    def turn(overdue: bool) -> None:
        state.run("agent").observe.verify(
            "refund-turn", {"order": "A-1", "overdue": overdue}, group_id=group
        )

    turn(False)
    turn(False)
    promised = group_execution(wyrd_server, binding_id, WAIT_SECONDS)
    turn(False)
    turn(True)
    overdue = group_execution(wyrd_server, binding_id, WAIT_SECONDS, promised["execution_id"])
    turn(True)
    unchanged = group_execution(wyrd_server, binding_id, WAIT_SECONDS, overdue["execution_id"])
    # A paid-in-full correction is the latest fact, so the order recovers.
    turn(False)
    recovered = group_execution(wyrd_server, binding_id, WAIT_SECONDS, unchanged["execution_id"])
    state.shutdown()

    executions = [promised, overdue, unchanged, recovered]
    assert [
        (
            len(execution["group"]["sources"]["facts"]["execution_ids"]),
            execution["result"]["outcome"]["verdict"],
            [requirement["id"] for requirement in execution["result"]["outcome"]["requirements"]],
            len(execution["dispatches"]),
        )
        for execution in executions
    ] == [
        (2, "passed", ["latest-not-overdue"], 0),
        (4, "failed", ["latest-not-overdue"], 1),
        (5, "failed", ["latest-not-overdue"], 0),
        (6, "passed", ["latest-not-overdue"], 1),
    ], "only verdict changes dispatch"
    published = {execution["result_id"] for execution in executions}
    deadline = time.monotonic() + WAIT_SECONDS
    while True:
        wyrd_server.flush_bifrost()
        history = (
            Bifrost(client=admin)
            .sql(
                "SELECT execution_id, result_id, verdict, verifier_card_uid "
                "FROM bifrost.verification.executions "
                "WHERE binding_id = $1 AND result_id IS NOT NULL ORDER BY ended_at",
                [binding_id],
            )
            .to_arrow()
            .to_pylist()
        )
        if published <= {row["result_id"] for row in history}:
            break
        assert time.monotonic() < deadline, f"{published} are published: {history}"
        time.sleep(0.5)
    verifier = str(registered["refund-verifier"].uid)
    assert [execution["verifier_card_uid"] for execution in executions] == [verifier] * 4
    assert history == [
        {
            "execution_id": execution["execution_id"],
            "result_id": execution["result_id"],
            "verdict": execution["result"]["outcome"]["verdict"],
            "verifier_card_uid": verifier,
        }
        for execution in executions
    ], "every execution stays retained under its own result"
    with receiver.delivered:
        assert receiver.delivered.wait_for(
            lambda: len(receiver.to("/hooks/refund-verification")) >= 2, WAIT_SECONDS
        ), "the failure and the recovery each dispatch"
    alerts = sorted(
        (alert.body for alert in receiver.to("/hooks/refund-verification")),
        key=lambda body: body["verdict"] == "passed",
    )
    assert alerts == [
        {
            "execution_id": overdue["execution_id"],
            "result_id": history[1]["result_id"],
            "verdict": "failed",
            "group_id": group,
            "previous_result_id": history[0]["result_id"],
            "previous_verdict": "passed",
        },
        {
            "execution_id": recovered["execution_id"],
            "result_id": history[3]["result_id"],
            "verdict": "passed",
            "group_id": group,
            "previous_result_id": history[2]["result_id"],
            "previous_verdict": "failed",
        },
    ]
    with pytest.raises(WyrdError) as refused:
        declare(cards, "cards/verify_in_real_time/refund-on-failure.yaml")
    assert refused.value.code == "WYRD_SPEC_400_TRIGGER_ACTIVATION_MISMATCH"
    assert "verified_by[1].on_failure" in str(refused.value)


@pytest.mark.usefixtures("assistant_bundle")
def test_grouped_coding_uses_declared_sources(
    wyrd_server: WyrdTestServer,
    cards: Cards,
    receiver: Receiver,
    tmp_path: Path,
    fresh_telemetry_providers: None,
) -> None:
    registered = declare(cards, "cards/verify_in_real_time/coding.yaml")
    bundle = pull(cards, "coding", tmp_path)
    binding_id = group_binding(wyrd_server, cards, registered["coding"])
    wyrd_server.scoped_api_key("py_live_reader", ["tool:invoke", "bifrost_query:read"])
    principals = Principals(client_of(wyrd_server))
    coding = principal("coding")
    live_reader = principals.bind(
        {
            "subject": {"principal": {"id": coding, "kind": "service"}},
            "role": "py_live_reader",
            "scope": "all",
        }
    )
    state = WyrdState.from_path(bundle, WyrdClient(credential=service_key("coding")))
    state.configure()
    state.start_bifrost()
    tracer = trace.get_tracer("journey.coding")
    session = tracer.start_span("coding-session")
    with trace.use_span(session), tracer.start_as_current_span("edit-file"):
        pass
    trace_id = format(session.get_span_context().trace_id, "032x")
    group = f"session-{secrets.token_hex(4)}"
    calls = [
        {"call": "prompt", "tests": "passed"},
        {"call": "edit", "tests": "failed"},
        {"call": "test", "tests": "passed"},
    ]
    run = state.run("agent")
    verdicts = [
        run.observe.verify(
            "coding-turn", call=call, group_id=group, **({"trace": trace_id} if index == 0 else {})
        ).verdict
        for index, call in enumerate(calls)
    ]
    assert verdicts == ["passed", "failed", "passed"]
    empty = run.observe.verify("empty-each", [])
    assert empty.verdict == "inconclusive"
    assert [
        (requirement["id"], requirement["outcome"], requirement["reason"])
        for requirement in empty.requirements
    ] == [
        ("listed-ok", "inconclusive", "empty_selection"),
        ("items-ok", "inconclusive", "empty_selection"),
    ]
    with trace.use_span(session), tracer.start_as_current_span("late-test-run"):
        pass
    session.end()
    state.flush()

    judged = group_execution(wyrd_server, binding_id, WAIT_SECONDS)

    outcome = judged["result"]["outcome"]
    evidence = details(judged["execution_id"])["outcome"]["evidence"]
    assert evidence["calls"] == {"kind": "json", "value": calls}
    assert evidence["traces"] == {"kind": "json", "value": [trace_id, None, None]}
    assert evidence["tests"] == {
        "kind": "json",
        "value": ["passed", "failed", "passed"],
    }
    assert [
        (requirement["id"], requirement["outcome"]) for requirement in outcome["requirements"]
    ] == [("every-call-tested", "failed"), ("spans-reviewed", "passed")], outcome["requirements"]
    assert outcome["verdict"] == "failed"

    def reviews() -> list[str]:
        return [
            text
            for delivery in receiver.to(CALLS)
            if LIVE_REVIEW in (text := json.dumps(delivery.body)) and trace_id in text
        ]

    [ask] = [text for text in reviews() if '"role": "tool"' not in text]
    assert "edit-file" not in ask, "the trace slot carries its ID only"
    [read] = [text for text in reviews() if '"role": "tool"' in text]
    assert "edit-file" in read and "late-test-run" in read, "the check reads the spans live"

    principals.unbind(live_reader["id"])
    later = f"session-{secrets.token_hex(4)}"
    run.observe.verify("coding-turn", call=calls[0], trace=trace_id, group_id=later)
    revoked = group_execution(wyrd_server, binding_id, WAIT_SECONDS, judged["execution_id"])
    assert revoked["group_id"] == later
    [denied] = [text for text in reviews() if '"role": "tool"' in text and DENIED in text]
    assert "edit-file" not in denied, "a denied read returns nothing"
    state.shutdown()

    for relative, kind, code, reason in [
        ("invalid/coding-child", "Verifier", "WYRD_LOADER_400_INVALID_ENVELOPE", "child fields"),
        (
            "cards/verify_in_real_time/coding-unbound",
            "Service",
            "WYRD_SPEC_400_VALIDATION",
            "matches 0 bindings",
        ),
        (
            "cards/verify_in_real_time/support-ambiguous",
            "Service",
            "WYRD_SPEC_400_VALIDATION",
            "matches 2 bindings",
        ),
        (
            "cards/verify_in_real_time/support-undeclared",
            "Service",
            "WYRD_SPEC_400_VALIDATION",
            "does not declare",
        ),
        (
            "cards/verify_in_real_time/coding-cycle",
            "Service",
            "WYRD_SPEC_400_VALIDATION",
            "forms a source cycle",
        ),
        (
            "invalid/reserved-typed",
            "Verifier",
            "WYRD_LOADER_400_INVALID_ENVELOPE",
            "inputs.group_id",
        ),
        (
            "invalid/reserved-source",
            "Verifier",
            "WYRD_LOADER_400_INVALID_ENVELOPE",
            "inputs.group_id",
        ),
    ]:
        with pytest.raises(WyrdError) as refused:
            declare(cards, f"{relative}.yaml")
        name = relative.rsplit("/", 1)[-1]
        assert refused.value.code == code, name
        assert reason in f"{refused.value} {refused.value.details}", name
        with pytest.raises(WyrdError) as absent:
            cards.resolve_latest(kind, name)
        assert absent.value.code == "WYRD_REGISTRY_404_CARD_NOT_FOUND", name
    declare(cards, "cards/verify_in_real_time/coding-external.yaml")


def frame(directory: Path, label: str) -> Path:
    """A PNG frame in ``directory`` carrying the nine-byte ``label`` after its signature and a newline.

    Nine bytes start the label on a base64 boundary, so its base64 appears
    verbatim in the image data URL the judge receives.
    """
    assert len(label) == 9, "a frame label is nine bytes"
    path = directory / f"{label}.png"
    path.write_bytes(b"\x89PNG\r\n\x1a\n\n" + label.encode())
    return path


def submit_frames(state: WyrdState, group: str, paths: list[Path]) -> list[verify.Execution]:
    """Submit each frame at ``paths`` to ``frame-verifier`` in one Run under ``group``."""
    run = state.run("agent")
    executions = []
    for path in paths:
        queued = run.observe.submit("frame-verifier", verify.File(path), group_id=group)
        assert isinstance(queued, verify.Execution)
        executions.append(queued)
    return executions


@pytest.mark.usefixtures("assistant_bundle")
def test_grouped_sampled_frames_use_visible_outcomes(
    wyrd_server: WyrdTestServer, cards: Cards, receiver: Receiver, tmp_path: Path
) -> None:
    registered = declare(cards, "cards/verify_in_real_time/frames.yaml")
    declare(cards, "cards/verify_in_real_time/frames-other.yaml")
    binding_id = group_binding(wyrd_server, cards, registered["frames"])
    bundle = pull(cards, "frames", tmp_path / "frames")
    state = WyrdState.from_path(bundle, WyrdClient(credential=service_key("frames")))
    state.start_bifrost()
    other = WyrdState.from_path(
        pull(cards, "frames-other", tmp_path / "other"),
        WyrdClient(credential=service_key("frames-other")),
    )
    other.start_bifrost()
    events = {name: f"{name}-{secrets.token_hex(4)}" for name in ("empty", "failing", "many")}

    def reported(event: str) -> None:
        state.run("agent").observe.verify(
            "event-fact", {"event_id": event, "detected": True}, group_id=event
        )

    def judged_after(after: str | None) -> verify.ExecutionState:
        state.flush()
        return group_execution(wyrd_server, binding_id, WAIT_SECONDS, after)

    def badged(judged: verify.ExecutionState) -> tuple[str, str]:
        outcome = judged["result"]["outcome"]
        [requirement] = outcome["requirements"]
        return outcome["verdict"], requirement["reason"]

    reported(events["empty"])
    judged = judged_after(None)
    assert judged["group_id"] == events["empty"]
    assert badged(judged) == ("inconclusive", "empty_selection")
    assert details(judged["execution_id"])["outcome"]["evidence"]["outcomes"] == {
        "kind": "json",
        "value": [],
    }

    paths = [frame(tmp_path, f"fail-{index:04}") for index in range(19)]
    paths.insert(7, frame(tmp_path, UNBADGED))
    executions = submit_frames(state, events["failing"], paths)
    for foreign in submit_frames(other, events["failing"], [frame(tmp_path, "other-001")]):
        foreign.wait(WAIT_SECONDS)
    unauthorized = wyrd_server.scoped_api_key(
        "py_frames_denied", [verifier_run(cards, "answer-check")]
    )
    with pytest.raises(WyrdError) as denied:
        WyrdState.from_path(bundle, WyrdClient(credential=unauthorized)).run(
            "agent"
        ).observe.submit(
            "frame-verifier", verify.File(frame(tmp_path, "denied-01")), group_id=events["failing"]
        )
    assert denied.value.code == DENIED
    reported(events["failing"])
    for execution in executions:
        execution.wait(WAIT_SECONDS)
    judged = judged_after(judged["execution_id"])
    assert judged["group_id"] == events["failing"]
    coverage = judged["group"]["sources"]
    # Frames ingested in one batch share its ingest time, so their list
    # order is by execution ID rather than by submission.
    listed = coverage["outcomes"]["execution_ids"]
    assert len(listed) == 20
    assert set(listed) == {execution.id for execution in executions}, (
        "only the Service's own frames"
    )
    assert len(coverage["event"]["execution_ids"]) == 1
    expected = ["failed" if id == executions[7].id else "passed" for id in listed]
    outcome = judged["result"]["outcome"]
    assert details(judged["execution_id"])["outcome"]["evidence"]["outcomes"] == {
        "kind": "json",
        "value": expected,
    }
    assert outcome["verdict"] == "failed"

    paths = [frame(tmp_path, f"many-{index:04}") for index in range(21)]
    executions = submit_frames(state, events["many"], paths)
    reported(events["many"])
    for execution in executions:
        execution.wait(WAIT_SECONDS)
    judged = judged_after(judged["execution_id"])
    assert judged["group_id"] == events["many"]
    assert sorted(judged["group"]["sources"]["outcomes"]["execution_ids"]) == sorted(
        execution.id for execution in executions
    ), "twenty-one frames are judged like any other group"
    assert details(judged["execution_id"])["outcome"]["evidence"]["outcomes"] == {
        "kind": "json",
        "value": ["passed"] * 21,
    }
    assert judged["result"]["outcome"]["verdict"] == "passed"
    frames_judged = [d for d in receiver.to(CALLS) if FRAME_CLAIM in json.dumps(d.body)]
    assert len(frames_judged) == 20 + 1 + 21, "every frame is judged once"
    state.shutdown()
    other.shutdown()


def group_executions(server: WyrdTestServer, binding_id: str, groups: list[str]) -> list[str]:
    """The executions of ``binding_id``'s retained executions of ``groups``, oldest first."""
    server.flush_bifrost()
    rows = Bifrost(client=client_of(server)).sql(
        "SELECT execution_id FROM bifrost.verification.executions "
        "WHERE binding_id = $1 AND group_id IN ($2, $3) AND result_id IS NOT NULL "
        "ORDER BY ended_at",
        [binding_id, *groups],
        model=Retained,
    )
    return [row.execution_id for row in rows]


@pytest.mark.usefixtures("assistant_bundle")
def test_grouped_conversations_coexist_with_drift(
    wyrd_server: WyrdTestServer,
    cards: Cards,
    assistant: WyrdState,
    other_tenant: str,
    tmp_path: Path,
) -> None:
    registered = declare(cards, "cards/verify_in_real_time/support.yaml")
    key = service_key("support")
    binding_id = group_binding(wyrd_server, cards, registered["support"])
    state = WyrdState.from_path(pull(cards, "support", tmp_path / "a"), WyrdClient(credential=key))
    state.start_bifrost()
    assistant.start_bifrost()
    suffix = secrets.token_hex(4)
    a, b = f"conv-a-{suffix}", f"conv-b-{suffix}"

    def turn(answer: str) -> dict:
        return {"answer": answer}

    sampled = assistant.run("model").observe.submit("latency-drift", {"latency": 12.5})
    assert isinstance(sampled, verify.Recorded)
    state.run("agent").observe.verify("turn-check", turn("a1"), group_id=a)
    state.run("agent").observe.verify("turn-check", turn("b1"), group_id=b)
    queued = state.run("agent").observe.submit("turn-check", turn("a2"), group_id=a)
    assert isinstance(queued, verify.Execution)
    state.run("agent").observe.verify("turn-check", turn(""), group_id=b)
    solo = state.run("agent").observe.verify("turn-check", turn("solo"))
    queued.wait(WAIT_SECONDS)
    newer = declare(cards, "cards/verify_in_real_time/turn-check-newer.yaml")
    late = enqueue_over_http(
        wyrd_server,
        WyrdClient(credential=key, workload_uid=str(registered["support"].uid)),
        f"support-newer-{suffix}",
        {
            "verifier_card_uid": str(newer["turn-check"].uid),
            "card_uid": str(registered["assistant-agent"].uid),
            "group_id": a,
            "inputs": {"turn": {"kind": "json", "value": turn("newer")}},
        },
    )
    admin = client_of(wyrd_server)
    verify.Execution.connect(late, admin).wait(WAIT_SECONDS)
    tenant_b = client_of(
        wyrd_server,
        wyrd_server.bootstrap_service_in_tenant(other_tenant, ["admin"], name=f"b-admin-{suffix}"),
    )
    b_cards = Cards(tenant_b)
    declare(b_cards, "cards/verify_in_real_time/support.yaml")
    b_key = service_key("support", tenant_b)
    b_state = WyrdState.from_path(
        pull(b_cards, "support", tmp_path / "b"), WyrdClient(credential=b_key)
    )
    b_state.start_bifrost()
    b_state.run("agent").observe.verify("turn-check", turn("tenant b"), group_id=a)
    for each in (state, assistant, b_state):
        each.shutdown()

    deadline = time.monotonic() + WAIT_SECONDS
    while len(executions := group_executions(wyrd_server, binding_id, [a, b])) < 2:
        assert time.monotonic() < deadline, "both conversations are verified"
        time.sleep(0.5)
    judged = {}
    for execution_id in executions:
        execution = verify.Execution.connect(execution_id, admin).status()
        outcome = execution["result"]["outcome"]
        judged[execution["group_id"]] = (
            len(execution["group"]["sources"]["turns"]["execution_ids"]),
            details(execution_id, admin)["outcome"]["evidence"]["turns"],
            outcome["verdict"],
        )
    assert judged == {
        a: (2, {"kind": "json", "value": [turn("a1"), turn("a2")]}, "passed"),
        b: (2, {"kind": "json", "value": [turn("b1"), turn("")]}, "failed"),
    }, "each conversation judges only its own pinned turns"
    ungrouped = Bifrost(client=admin).sql(
        "SELECT execution_id FROM bifrost.verification.executions "
        "WHERE execution_id = $1 AND group_id IS NULL",
        [solo.execution_id],
        model=Retained,
    )
    assert len(ungrouped) == 1, "the ungrouped turn joins no group"
    quiet = time.monotonic() + 8
    while time.monotonic() < quiet:
        assert group_executions(wyrd_server, binding_id, [a, b]) == executions, (
            "without new activity a judged group is not read again"
        )
        time.sleep(0.5)


def _staging_capacity() -> int:
    """Smallest boot-valid Scribe outbox capacity whose reserved share is even."""
    capacity = MIN_SCRIBE_OUTBOX_CAPACITY
    while (capacity * 3 // 4) % 2 != 0:
        capacity += 1
    return capacity


STAGING_CAPACITY = _staging_capacity()
"""Scribe outbox capacity of the staging-pressure story: the smallest
boot-valid capacity whose reserved three-quarters share is even, so two-write
verifier calls fill every reserved slot without remainder."""

STAGING_BURST = STAGING_CAPACITY * 3 // 4 // 2
"""Direct judgments that hold the whole reserved share, an inputs and a result
write each. The server's own background writes, such as object inventory
records, also reserve from the share while staged, so a judgment refused before
the burst is complete is retried after they drain; once the burst holds every
slot, no other call can fit."""

JUDGE_DELAY_SECONDS = 15.0
"""How long the staging-pressure story's judge holds each call."""

STAGING_FULL = "WYRD_VERIFICATION_429_STAGING_FULL"


def reaches_judge(judge: Receiver, calls: int, judging: Future[verify.VerificationResult]) -> bool:
    """Block until ``judge`` has received ``calls`` judge calls or ``judging`` ends; whether the judge was reached."""

    def wake(_: Future[verify.VerificationResult]) -> None:
        with judge.delivered:
            judge.delivered.notify_all()

    judging.add_done_callback(wake)
    with judge.delivered:
        assert judge.delivered.wait_for(
            lambda: len(judge.to(CALLS)) >= calls or judging.done(), WAIT_SECONDS
        )
        return len(judge.to(CALLS)) >= calls


def test_verification_staging_refuses_and_recovers(tmp_path: Path) -> None:
    with (
        serving(delay=JUDGE_DELAY_SECONDS) as judge,
        WyrdTestServer(
            verification_runtime=True,
            provider_base_url=judge.url,
            scribe_outbox_capacity=STAGING_CAPACITY,
        ) as server,
    ):
        bundle = registered_assistant(WyrdClient(), tmp_path / "assistant", server)
        state = hydrated(bundle, WyrdClient(credential=service_key("assistant")))
        neighbor_admin = server.bootstrap_service_in_tenant(
            server.seed_tenant("burst-neighbor"), ["admin"], name="burst-admin"
        )
        neighbor_client = client_of(server, neighbor_admin)
        neighbor = hydrated(
            registered_assistant(neighbor_client, tmp_path / "neighbor"),
            client_of(server, service_key("assistant", neighbor_client)),
        )
        cards = Cards(WyrdClient())
        registered = declare(cards, "cards/verify_in_real_time/support.yaml")
        binding_id = group_binding(server, cards, registered["support"])
        support = WyrdState.from_path(
            pull(cards, "support", tmp_path / "support"),
            WyrdClient(credential=service_key("support")),
        )
        support.start_bifrost()
        group = f"pressured-{secrets.token_hex(4)}"
        pressured = {"answer": "pressured"}
        server.flush_bifrost()

        offered = 0
        with ThreadPoolExecutor(max_workers=STAGING_CAPACITY) as pool:
            burst = []
            refusals = 0
            while len(burst) < STAGING_BURST:
                judging = pool.submit(
                    lambda: state.run("agent").observe.verify("answer-judged", "yes")
                )
                if not reaches_judge(judge, len(burst) + 1, judging):
                    with pytest.raises(WyrdError) as filled:
                        judging.result()
                    assert filled.value.code == STAGING_FULL
                    refusals += 1
                    assert refusals <= STAGING_BURST, (
                        f"staging refused {refusals} judgments with only {len(burst)} held; "
                        "drained background writes must free the verify share"
                    )
                    server.flush_bifrost()
                    continue
                burst.append(judging)
                if len(burst) == 1:
                    accepted = neighbor.run("agent").observe.submit("answer-check", "yes")
                    assert isinstance(accepted, verify.Execution)
                    neighbor_waits = pool.submit(accepted.wait, WAIT_SECONDS)
                    while True:
                        normal = state.run("agent").observe.submit("answer-check", "yes")
                        assert isinstance(normal, verify.Execution)
                        assert normal.wait(WAIT_SECONDS).verdict == "passed"
                        offered += 1
                        if neighbor_waits.done():
                            break
                    assert neighbor_waits.result().verdict == "passed"
                    assert not burst[0].done(), "the burst's judgment is still in flight"
                    server.flush_bifrost()

            refused_run = state.run("agent")
            grouped_run = support.run("agent")
            for call in (
                lambda: refused_run.observe.verify("answer-check", "yes"),
                lambda: refused_run.observe.submit("answer-check", "yes"),
                lambda: grouped_run.observe.verify("turn-check", pressured, group_id=group),
                lambda: grouped_run.observe.submit("turn-check", pressured, group_id=group),
            ):
                with pytest.raises(WyrdError) as refused:
                    call()
                assert refused.value.code == STAGING_FULL
                assert refused.value.status == 429
                assert refused.value.details["retry_after_seconds"] == 1
            assert not any(judging.done() for judging in burst)
            assert [judging.result().verdict for judging in burst] == ["passed"] * len(burst)

        server.flush_bifrost()
        recovered = refused_run.observe.submit("answer-check", "yes")
        assert isinstance(recovered, verify.Execution)
        judged = recovered.wait(WAIT_SECONDS)
        assert (judged.verdict, judged.run_id) == ("passed", refused_run.run_id)
        grouped_run.observe.verify("turn-check", pressured, group_id=group)
        support.shutdown()
        grouped = group_execution(server, binding_id, WAIT_SECONDS)
        assert grouped["group_id"] == group
        assert details(grouped["execution_id"], client_of(server))["outcome"]["evidence"][
            "turns"
        ] == {
            "kind": "json",
            "value": [pressured],
        }, "the refused grouped turn staged nothing"

        server.flush_bifrost()
        rows = Bifrost(client=client_of(server)).sql(
            "SELECT count(*) AS n FROM bifrost.verification.executions", model=Count
        )
        assert [row.n for row in rows] == [len(burst) + 3 + offered]
