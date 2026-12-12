"""Control A (Anthropic): single-shot Messages API with both PDFs and CSV attached."""

from __future__ import annotations

import base64
import json
import time
from dataclasses import dataclass
from typing import Any

from ...corpus import (
    ACTIVE_POLICY_FILE,
    FEE_SCHEDULE_FILE,
    SUPERSEDED_POLICY_FILE,
    PolicyCorpus,
    PolicyQuestion,
)
from ...grader import ArmAnswer
from ..common import (
    MAX_OUTPUT_TOKENS,
    SHARED_SYSTEM_RULES,
    control_json_schema,
    estimate_control_cost,
    parse_control_json,
    require_api_key,
    to_observed_citations,
)


@dataclass
class AnthropicControlRawArm:
    """Single-shot Anthropic Messages API arm (no tools, no Wyrd)."""

    model: str
    corpus: PolicyCorpus

    def __enter__(self) -> AnthropicControlRawArm:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        return None

    def ask(self, question: PolicyQuestion) -> ArmAnswer:
        """Attach all 3 files in one Anthropic Messages call and parse self-reported citations."""
        import anthropic

        started = time.monotonic()
        try:
            client = anthropic.Anthropic(api_key=require_api_key("anthropic"))
            v2_b64 = base64.b64encode(self.corpus.active_pdf_bytes).decode("ascii")
            v1_b64 = base64.b64encode(self.corpus.superseded_pdf_bytes).decode("ascii")
            csv_text = self.corpus.fee_csv_bytes.decode("utf-8")

            resp = client.messages.create(
                model=self.model,
                max_tokens=MAX_OUTPUT_TOKENS,
                system=(
                    f"{SHARED_SYSTEM_RULES} Respond ONLY with valid JSON matching:\n"
                    f"{json.dumps(control_json_schema())}"
                ),
                messages=[
                    {
                        "role": "user",
                        "content": [
                            {
                                "type": "document",
                                "title": ACTIVE_POLICY_FILE,
                                "source": {
                                    "type": "base64",
                                    "media_type": "application/pdf",
                                    "data": v2_b64,
                                },
                            },
                            {
                                "type": "document",
                                "title": SUPERSEDED_POLICY_FILE,
                                "source": {
                                    "type": "base64",
                                    "media_type": "application/pdf",
                                    "data": v1_b64,
                                },
                            },
                            {
                                "type": "text",
                                "text": (
                                    f"File: {FEE_SCHEDULE_FILE}\n```csv\n{csv_text}\n```\n\n"
                                    f"Question: {question.question}"
                                ),
                            },
                        ],
                    }
                ],
            )
            text = "".join(
                getattr(block, "text", "")
                for block in resp.content
                if getattr(block, "type", "") == "text"
            )
            payload = parse_control_json(text)
            in_tok = int(getattr(resp.usage, "input_tokens", 0) or 0)
            out_tok = int(getattr(resp.usage, "output_tokens", 0) or 0)
            cached = int(getattr(resp.usage, "cache_read_input_tokens", 0) or 0)
            return ArmAnswer(
                status=payload.status,
                answer=payload.answer,
                citations=to_observed_citations(payload.citations),
                turns=1,
                input_tokens=in_tok,
                cached_input_tokens=cached,
                output_tokens=out_tok,
                cost_usd=estimate_control_cost(self.model, in_tok, cached, out_tok),
                elapsed_seconds=time.monotonic() - started,
            )
        except Exception as exc:
            return ArmAnswer(
                status="error",
                answer=None,
                citations=(),
                turns=1,
                elapsed_seconds=time.monotonic() - started,
                error=f"{type(exc).__name__}: {exc}",
            )
