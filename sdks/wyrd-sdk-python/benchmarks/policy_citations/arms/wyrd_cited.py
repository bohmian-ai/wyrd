"""Experiment arm: Wyrd direct verification with ``citations_required=True``.

Uploads all 3 policy files as Wyrd Artifact Cards, declares a direct Agent Verifier
with ``Check.agent(agent).citations_required(True)`` and ``artifacts.open``, runs
each question through ``run.observe.verify_typed``, and reads server-validated
citations from ``Execution.details()`` plus exact USD cost from ``bifrost.gateway.calls``.
"""

from __future__ import annotations

import tempfile
import time
from collections.abc import Mapping
from dataclasses import dataclass
from decimal import Decimal
from pathlib import Path
from typing import Any

from pydantic import BaseModel, ConfigDict
from wyrd.bifrost import Bifrost
from wyrd.cards import CardRef, Cards
from wyrd.client import WyrdClient
from wyrd.gateway_admin import Gateway, GatewayOperation, ProviderAuth, ProviderDeployment
from wyrd.prompt import (
    AnthropicSettings,
    GeminiSettings,
    OpenAIResponsesSettings,
    Prompt,
    ResponseFormat,
)
from wyrd.state import WyrdState
from wyrd.testing import WyrdTestServer, cli
from wyrd.verify import (
    Agent,
    AgentRunConfig,
    ArtifactRef,
    Check,
    Execution,
    ExecutionRoute,
    InputSlot,
    Requirement,
    Service,
    Verifier,
)

from ..corpus import (
    ACTIVE_POLICY_FILE,
    FEE_SCHEDULE_FILE,
    SUPERSEDED_POLICY_FILE,
    PolicyCorpus,
    PolicyQuestion,
)
from ..grader import ArmAnswer, ObservedCitation
from .common import (
    AGENT_TIMEOUT_MS,
    MAX_ITERATIONS,
    MAX_OUTPUT_TOKENS,
    MODEL_PROVIDERS,
    SHARED_SYSTEM_RULES,
    PolicyAnswerPayload,
    require_api_key,
)


class _GatewayCallRow(BaseModel):
    model_config = ConfigDict(extra="allow")

    usage: list[dict[str, Any]] | None = None
    cost: str | float | Decimal | None = None


@dataclass
class WyrdCitedArm:
    """Experiment arm: reusable ``WyrdTestServer`` session with ``citations_required=True``."""

    model: str
    corpus: PolicyCorpus
    _tmp: tempfile.TemporaryDirectory[str] | None = None
    _server: WyrdTestServer | None = None
    _admin: WyrdClient | None = None
    _state: WyrdState | None = None
    _uid_to_file: dict[str, str] | None = None
    _artifact_refs: dict[str, ArtifactRef] | None = None

    def __enter__(self) -> WyrdCitedArm:
        provider = MODEL_PROVIDERS[self.model]
        api_key = require_api_key(provider)
        self._tmp = tempfile.TemporaryDirectory(prefix="wyrd-policy-bench-")
        tmp_path = Path(self._tmp.name)
        file_paths = self.corpus.write_to_dir(tmp_path / "corpus")

        self._server = WyrdTestServer(
            mutate_env=False,
            verification_runtime=True,
            live_providers=True,
        )
        self._server.__enter__()
        self._admin = WyrdClient(
            server_url=self._server.base_url,
            credential=self._server.api_key,
            grpc_url=self._server.grpc_url,
        )

        # 1. Register provider credential and gateway deployment.
        cred_name = f"bench-{provider}"
        cli.put_provider_credential(
            {
                "name": cred_name,
                "provider": provider,
                "source": {"managed_secret": {"secret": api_key}},
            },
            client=self._admin,
        )
        auth: ProviderAuth
        if provider == "anthropic":
            auth = {"api_key_header": {"header": "x-api-key", "credential": cred_name}}
        elif provider == "gemini":
            auth = {"api_key_header": {"header": "x-goog-api-key", "credential": cred_name}}
        else:
            auth = {"bearer": {"credential": cred_name}}

        capabilities: list[GatewayOperation] = (
            ["chat_completions", "responses"] if provider == "openai" else ["chat_completions"]
        )
        deployment: ProviderDeployment = {
            "name": provider,
            "adapter": provider,
            "auth": auth,
            "models": [self.model],
            "capabilities": capabilities,
        }
        Gateway(self._admin).put_deployment(deployment)

        # 2. Upload all 3 corpus files as Wyrd Artifact Cards.
        cards = Cards(self._admin)
        uid_to_file: dict[str, str] = {}
        artifact_refs: dict[str, ArtifactRef] = {}
        for fname, card_name in (
            (ACTIVE_POLICY_FILE, "meridian-policy-v2"),
            (SUPERSEDED_POLICY_FILE, "meridian-policy-v1"),
            (FEE_SCHEDULE_FILE, "meridian-fee-schedule-v2"),
        ):
            ref = cards.upload_artifact(
                file_paths[fname],
                {"name": card_name, "version": "1.0.0"},
            )
            assert ref.uid is not None
            uid_to_file[ref.uid] = fname
            artifact_refs[fname] = ArtifactRef(ref, fname)
        self._uid_to_file = uid_to_file
        self._artifact_refs = artifact_refs
        self._server.flush_bifrost(to="published")

        # 3. Declare the direct Agent Verifier with citations_required=True.
        service = build_wyrd_service(self.model)
        WyrdState.declare(service, client=self._admin)
        bundle = cards.pull(
            CardRef("Service", "meridian-policy-service", "1.0.0"),
            tmp_path / "bundle",
        ).destination
        self._state = WyrdState.from_path(bundle, self._admin)
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if self._server is not None:
            self._server.__exit__(exc_type, exc, tb)
            self._server = None
        if self._tmp is not None:
            self._tmp.cleanup()
            self._tmp = None

    def ask(self, question: PolicyQuestion) -> ArmAnswer:
        """Run one direct Wyrd verification check with ``citations_required=True``."""
        assert self._server is not None
        assert self._admin is not None
        assert self._state is not None
        assert self._uid_to_file is not None
        assert self._artifact_refs is not None

        started = time.monotonic()
        try:
            with self._state.run() as run:
                run_id = run.run_id
                result = run.observe.verify_typed(
                    "policy-qa",
                    PolicyAnswerPayload,
                    question=question.question,
                    policy_v2=self._artifact_refs[ACTIVE_POLICY_FILE],
                    policy_v1=self._artifact_refs[SUPERSEDED_POLICY_FILE],
                    fee_schedule=self._artifact_refs[FEE_SCHEDULE_FILE],
                )
            elapsed = time.monotonic() - started
            self._server.flush_bifrost(to="published")

            # Read exact token usage and USD cost recorded by the Wyrd gateway.
            rows: list[_GatewayCallRow] = Bifrost(client=self._admin).sql(
                "SELECT usage, cost FROM bifrost.gateway.calls WHERE run_id = $1 ORDER BY started_at",
                [run_id],
                model=_GatewayCallRow,
            )
            total_in = total_cached = total_out = 0
            any_cached = False
            total_cost = Decimal(0)
            all_priced = bool(rows)
            for row in rows:
                for entry in row.usage or []:
                    dim = entry.get("dimension")
                    qty = int(float(entry.get("quantity", 0)))
                    if dim == "input_tokens":
                        total_in += qty
                    elif dim == "cache_read_input_tokens":
                        total_cached += qty
                        any_cached = True
                    elif dim == "output_tokens":
                        total_out += qty
                if row.cost is not None:
                    total_cost += Decimal(str(row.cost))
                else:
                    all_priced = False

            [req] = result.requirements
            data: PolicyAnswerPayload | None = req.get("data")
            raw_citations = req.get("citations") or []
            rejected = req.get("rejected_citations") or []

            # Map server-validated citation slots back to corpus filenames via Execution.details().
            details = Execution(result.execution_id, client=self._admin).details()
            evidence = details["outcome"].get("evidence") or {}
            observed_cits = _extract_wyrd_citations(raw_citations, evidence, self._uid_to_file)

            if data is None:
                return ArmAnswer(
                    status="error",
                    answer=None,
                    citations=observed_cits,
                    rejected_citations_count=len(rejected),
                    turns=len(rows),
                    input_tokens=total_in,
                    cached_input_tokens=total_cached if any_cached else None,
                    output_tokens=total_out,
                    cost_usd=float(total_cost) if all_priced else None,
                    elapsed_seconds=elapsed,
                    error=f"verdict={result.verdict}: {req.get('reason')}",
                )

            return ArmAnswer(
                status=data.status,
                answer=data.answer,
                citations=observed_cits,
                rejected_citations_count=len(rejected),
                turns=len(rows),
                input_tokens=total_in,
                cached_input_tokens=total_cached if any_cached else None,
                output_tokens=total_out,
                cost_usd=float(total_cost) if all_priced else None,
                elapsed_seconds=elapsed,
                error=None
                if result.verdict == "passed"
                else f"verdict={result.verdict}: {req.get('reason')}",
            )
        except Exception as exc:
            return ArmAnswer(
                status="error",
                answer=None,
                citations=(),
                elapsed_seconds=time.monotonic() - started,
                error=f"{type(exc).__name__}: {exc}",
            )


def build_wyrd_service(model: str) -> Service:
    """Build the provider-agnostic Wyrd Service + Agent Verifier for ``model``.

    Mounts all three Artifact inputs into the check's ``workspace`` so Wyrd provides
    its native evidence workspace tools (``fs.extract``, ``fs.search``, ``fs.read``)
    and enforces ``citations_required(True)`` against the original input slots.

    Pure construction (no IO); can be validated offline via ``service.validate()``.
    """
    provider = MODEL_PROVIDERS[model]
    instructions = (
        f"{SHARED_SYSTEM_RULES} "
        "The three documents are mounted in your workspace under /inputs:\n"
        f"- /inputs/{ACTIVE_POLICY_FILE} (PDF — run fs.extract to /work/v2.txt, then use fs.search/fs.read with view='evidence')\n"
        f"- /inputs/{SUPERSEDED_POLICY_FILE} (PDF — only extract if needed)\n"
        f"- /inputs/{FEE_SCHEDULE_FILE} (CSV — search or read directly with view='evidence')\n"
        "Always read or search with view='evidence' so every passage returns a citable reference, "
        "and cite the exact evidence reference(s) supporting your answer (for not_found answers, "
        "cite the Scope Notice H.1 reference on page 24 or the searched/read passage confirming absence)."
    )
    user_tpl = "Question: ${question}"
    rf = ResponseFormat.verdict(PolicyAnswerPayload)

    if provider == "openai":
        prompt = Prompt.openai_responses(
            model,
            instructions=instructions,
            messages=user_tpl,
            response_format=rf,
            model_settings=OpenAIResponsesSettings(
                max_output_tokens=MAX_OUTPUT_TOKENS,
                reasoning={"effort": "low"},
            ),
        )
    elif provider == "anthropic":
        prompt = Prompt.anthropic(
            model,
            system=instructions,
            messages=user_tpl,
            response_format=rf,
            model_settings=AnthropicSettings(max_tokens=MAX_OUTPUT_TOKENS),
        )
    else:
        prompt = Prompt.gemini(
            model,
            system=instructions,
            messages=user_tpl,
            response_format=rf,
            model_settings=GeminiSettings(
                generation_config={
                    "max_output_tokens": MAX_OUTPUT_TOKENS,
                    "thinking_config": {"thinking_budget": 256},
                }
            ),
        )

    agent = Agent(
        "policy-citation-analyst",
        prompt=prompt,
        tool_names=["fs.extract", "fs.search", "fs.read"],
        run_config=AgentRunConfig(
            max_iterations=MAX_ITERATIONS,
            timeout_ms=AGENT_TIMEOUT_MS,
        ),
        execution_route=ExecutionRoute.wyrd_gateway(deployment=provider),
    )
    verifier = Verifier(
        "policy-qa",
        requirements=[
            Requirement(
                "grounded-policy-answer",
                "Answer the compliance question accurately with verified evidence citations.",
                Check.agent(
                    agent,
                    inputs={"question": "inputs.question"},
                    workspace={
                        f"/inputs/{ACTIVE_POLICY_FILE}": "inputs.policy_v2",
                        f"/inputs/{SUPERSEDED_POLICY_FILE}": "inputs.policy_v1",
                        f"/inputs/{FEE_SCHEDULE_FILE}": "inputs.fee_schedule",
                    },
                ).citations_required(True),
            )
        ],
        inputs={
            "question": str,
            "policy_v2": InputSlot.media(["pdf"]),
            "policy_v1": InputSlot.media(["pdf"]),
            "fee_schedule": InputSlot.media(["csv"]),
        },
    )
    return Service("meridian-policy-service", "1.0.0").verified_by([verifier])


_SLOT_TO_FILE: dict[str, str] = {
    "policy_v2": ACTIVE_POLICY_FILE,
    "policy_v1": SUPERSEDED_POLICY_FILE,
    "fee_schedule": FEE_SCHEDULE_FILE,
}


def _extract_wyrd_citations(
    raw_citations: list[Any],
    evidence: Mapping[str, Any],
    uid_to_file: Mapping[str, str],
) -> tuple[ObservedCitation, ...]:
    """Resolve Wyrd evidence slots and locators into normalized ``ObservedCitation`` rows."""
    observed: list[ObservedCitation] = []
    for cit in raw_citations:
        slot = cit.get("slot")
        ev = evidence.get(slot) if slot else None
        fname = _SLOT_TO_FILE.get(str(slot), "")
        if not fname and isinstance(ev, Mapping) and ev.get("kind") == "artifact":
            art = ev.get("artifact") or {}
            uid = art.get("uid") if isinstance(art, Mapping) else None
            fname = uid_to_file.get(str(uid), str(ev.get("path") or ""))

        loc = cit.get("locator") or {}
        page = loc.get("page") if isinstance(loc, Mapping) else None
        row_start: int | None = None
        row_end: int | None = None
        if isinstance(loc, Mapping):
            lines = loc.get("lines")
            if isinstance(lines, Mapping) and "start" in lines:
                row_start = int(lines["start"])
                row_end = int(lines.get("end", row_start))
            elif "row" in loc or "start_row" in loc:
                raw_start = loc.get("row") or loc.get("start_row")
                if raw_start is not None:
                    row_start = int(raw_start)
                raw_end = loc.get("end_row")
                if raw_end is not None:
                    row_end = int(raw_end)
            elif isinstance(loc.get("rows"), list) and loc["rows"]:
                row_start = int(min(loc["rows"]))
                row_end = int(max(loc["rows"]))

        quote = cit.get("quote")
        observed.append(
            ObservedCitation(
                file=fname,
                page=int(page) if page is not None else None,
                row=row_start,
                row_end=row_end,
                quote=str(quote) if quote is not None else None,
                server_validated=True,
            )
        )
    return tuple(observed)
