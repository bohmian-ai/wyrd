"""The Wyrd arm: a direct Agent check whose citations the server validates.

The raw policy PDFs and fee schedule are uploaded as Artifact Cards and mounted under
``/inputs`` of an Agent check that may call only ``fs.search``, ``fs.read`` and ``code.run``.
Each question is one verification; its citations, tool calls and gateway cost come back
from the server.
"""

from __future__ import annotations

import tempfile
import time
from collections.abc import Generator
from contextlib import contextmanager
from dataclasses import dataclass
from decimal import Decimal
from pathlib import Path
from typing import TYPE_CHECKING

from pydantic import BaseModel
from wyrd.bifrost import Bifrost
from wyrd.cards import Cards
from wyrd.client import WyrdClient
from wyrd.gateway_admin import Gateway, ProviderAuth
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

if TYPE_CHECKING:
    from wyrd.verify import Citation

from .corpus import (
    ACTIVE_POLICY_FILE,
    FEE_SCHEDULE_FILE,
    SUPERSEDED_POLICY_FILE,
    PolicyCorpus,
    PolicyQuestion,
)
from .grader import ArmAnswer, ObservedCitation
from .task import (
    AGENT_TIMEOUT_MS,
    GEMINI_THINKING_BUDGET,
    MAX_ITERATIONS,
    MAX_OUTPUT_TOKENS,
    MODELS,
    OPENAI_REASONING,
    QUESTION_TEMPLATE,
    SYSTEM_INSTRUCTION,
    PolicyAnswer,
    Provider,
    api_key,
)

TOOL_NAMES = ["fs.search", "fs.read", "code.run"]
"""The only tools the Agent may call: it searches and reads the raw files itself."""

DOCUMENTS = {
    "policy_v2": (ACTIVE_POLICY_FILE, "meridian-policy-v2"),
    "policy_v1": (SUPERSEDED_POLICY_FILE, "meridian-policy-v1"),
    "fee_schedule": (FEE_SCHEDULE_FILE, "meridian-fee-schedule-v2"),
}
"""Each Verifier input slot, the corpus file it carries, and that file's Artifact Card name."""

GATEWAY_AUTH: dict[Provider, ProviderAuth] = {
    "openai": {"bearer": {"credential": "bench-openai"}},
    "anthropic": {"api_key_header": {"header": "x-api-key", "credential": "bench-anthropic"}},
    "gemini": {"api_key_header": {"header": "x-goog-api-key", "credential": "bench-gemini"}},
}
"""How the gateway authenticates upstream with the provider credential ``bench-<provider>``."""


def policy_prompt(model: str) -> Prompt:
    """The Agent's prompt: the shared instruction and question, in ``model``'s native format.

    ``${question}`` is bound on the server from the Verifier's ``question`` input.
    """
    question = QUESTION_TEMPLATE.format(question="${question}")
    answer = ResponseFormat.verdict(PolicyAnswer)
    provider = MODELS[model]
    if provider == "openai":
        return Prompt.openai_responses(
            model,
            instructions=SYSTEM_INSTRUCTION,
            messages=question,
            response_format=answer,
            model_settings=OpenAIResponsesSettings(
                max_output_tokens=MAX_OUTPUT_TOKENS, reasoning=OPENAI_REASONING
            ),
        )
    if provider == "anthropic":
        return Prompt.anthropic(
            model,
            system=SYSTEM_INSTRUCTION,
            messages=question,
            response_format=answer,
            model_settings=AnthropicSettings(max_tokens=MAX_OUTPUT_TOKENS),
        )
    return Prompt.gemini(
        model,
        system=SYSTEM_INSTRUCTION,
        messages=question,
        response_format=answer,
        model_settings=GeminiSettings(
            generation_config={
                "max_output_tokens": MAX_OUTPUT_TOKENS,
                "thinking_config": {"thinking_budget": GEMINI_THINKING_BUDGET},
            }
        ),
    )


def policy_service(model: str) -> Service:
    """The Service whose ``policy-qa`` Verifier asks ``model`` one question with citations required."""
    analyst = Agent(
        "policy-citation-analyst",
        prompt=policy_prompt(model),
        tool_names=TOOL_NAMES,
        run_config=AgentRunConfig(max_iterations=MAX_ITERATIONS, timeout_ms=AGENT_TIMEOUT_MS),
        execution_route=ExecutionRoute.wyrd_gateway(deployment=MODELS[model]),
    )
    grounded_answer = Check.agent(
        analyst,
        inputs={"question": "inputs.question"},
        workspace={f"/inputs/{file}": f"inputs.{slot}" for slot, (file, _) in DOCUMENTS.items()},
    ).citations_required(True)
    policy_qa = Verifier(
        "policy-qa",
        requirements=[
            Requirement(
                "grounded-policy-answer",
                "Answer the compliance question accurately with verified evidence citations.",
                grounded_answer,
            )
        ],
        inputs={
            "question": str,
            "policy_v2": InputSlot.media(["pdf"]),
            "policy_v1": InputSlot.media(["pdf"]),
            "fee_schedule": InputSlot.media(["csv"]),
        },
    )
    return Service("meridian-policy-service", "1.0.0").verified_by([policy_qa])


class UsageEntry(BaseModel):
    """One metered quantity of a gateway call, such as ``input_tokens``."""

    dimension: str
    quantity: float


class GatewayCall(BaseModel):
    """The usage and priced cost the gateway recorded for one model call."""

    usage: list[UsageEntry] | None = None
    cost: Decimal | None = None


@dataclass(frozen=True)
class WyrdCitedArm:
    """The Wyrd arm for one model, over a running test server with the corpus uploaded."""

    server: WyrdTestServer
    client: WyrdClient
    state: WyrdState
    documents: dict[str, ArtifactRef]

    @classmethod
    @contextmanager
    def open(cls, model: str, corpus: PolicyCorpus) -> Generator[WyrdCitedArm]:
        """Start a test server with live providers, upload the corpus and declare the Service.

        Raises:
            RuntimeError: The model's provider API key is not set.
        """
        provider = MODELS[model]
        secret = api_key(provider)
        with (
            tempfile.TemporaryDirectory(prefix="wyrd-policy-bench-") as directory,
            WyrdTestServer(
                mutate_env=False, verification_runtime=True, live_providers=True
            ) as server,
        ):
            client = WyrdClient(
                server_url=server.base_url, credential=server.api_key, grpc_url=server.grpc_url
            )
            deploy_provider(client, model, provider, secret)
            documents = upload_documents(client, corpus.write_to_dir(Path(directory)))
            server.flush_bifrost(to="published")
            state = WyrdState.declare(policy_service(model), client)
            try:
                yield cls(server, client, state, documents)
            finally:
                state.shutdown()

    def ask(self, question: PolicyQuestion) -> ArmAnswer:
        """Verify one answer to ``question`` and report the server's citations, tools and cost."""
        started = time.monotonic()
        try:
            return self._verify(question, started)
        except (
            Exception
        ) as error:  # a failed verification is a graded error trial, not a stopped run
            return ArmAnswer(
                status="error",
                answer=None,
                citations=(),
                elapsed_seconds=time.monotonic() - started,
                error=f"{type(error).__name__}: {error}",
            )

    def _verify(self, question: PolicyQuestion, started: float) -> ArmAnswer:
        with self.state.run() as run:
            result = run.observe.verify_typed(
                "policy-qa", PolicyAnswer, question=question.question, **self.documents
            )
        elapsed = time.monotonic() - started
        self.server.flush_bifrost(to="published")
        calls = Bifrost(client=self.client).sql(
            "SELECT usage, cost FROM bifrost.gateway.calls WHERE run_id = $1 ORDER BY started_at",
            [run.run_id],
            model=GatewayCall,
        )
        details = Execution(result.execution_id, client=self.client).details()
        outcome = details["outcome"]
        [requirement] = result.requirements
        data: PolicyAnswer | None = requirement.get("data")
        tokens: dict[str, int] = {}
        for call in calls:
            for entry in call.usage or ():
                tokens[entry.dimension] = tokens.get(entry.dimension, 0) + int(entry.quantity)
        priced = bool(calls) and all(call.cost is not None for call in calls)
        return ArmAnswer(
            status="error" if data is None else data.status,
            answer=None if data is None else data.answer,
            citations=tuple(_observed(citation) for citation in requirement.get("citations") or ()),
            rejected_citations_count=len(requirement.get("rejected_citations") or ()),
            turns=len(calls),
            input_tokens=tokens.get("input_tokens", 0),
            cached_input_tokens=tokens.get("cache_read_input_tokens"),
            output_tokens=tokens.get("output_tokens", 0),
            cost_usd=float(sum(call.cost or 0 for call in calls)) if priced else None,
            elapsed_seconds=elapsed,
            error=None
            if result.verdict == "passed"
            else f"verdict={result.verdict}: {requirement.get('reason')}",
            tool_calls=tuple(
                str(call.get("tool"))
                for detail in outcome.get("requirements") or ()
                for call in detail.get("tool_calls") or ()
            ),
            transcript={"run_id": run.run_id, "details": details},
        )


def deploy_provider(client: WyrdClient, model: str, provider: Provider, secret: str) -> None:
    """Store the provider key as a managed credential and route ``model`` through the gateway."""
    cli.put_provider_credential(
        {
            "name": f"bench-{provider}",
            "provider": provider,
            "source": {"managed_secret": {"secret": secret}},
        },
        client=client,
    )
    Gateway(client).put_deployment(
        {
            "name": provider,
            "adapter": provider,
            "auth": GATEWAY_AUTH[provider],
            "models": [model],
            # The OpenAI Agent prompt is a Responses prompt.
            "capabilities": ["chat_completions", "responses"]
            if provider == "openai"
            else ["chat_completions"],
        }
    )


def upload_documents(client: WyrdClient, paths: dict[str, Path]) -> dict[str, ArtifactRef]:
    """Upload each corpus file byte for byte as its Artifact Card; return each slot's file reference."""
    cards = Cards(client)
    return {
        slot: ArtifactRef(
            cards.upload_artifact(paths[file], {"name": card, "version": "1.0.0"}), file
        )
        for slot, (file, card) in DOCUMENTS.items()
    }


def _observed(citation: Citation) -> ObservedCitation:
    """A server-validated citation, located by its input slot and its page or line range."""
    file, _ = DOCUMENTS[citation["slot"]]
    locator = citation.get("locator") or {}
    lines = locator.get("lines")
    return ObservedCitation(
        file,
        page=locator.get("page"),
        row=None if lines is None else lines["start"],
        row_end=None if lines is None else lines["end"],
        quote=citation.get("quote"),
        server_validated=True,
    )
