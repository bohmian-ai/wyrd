"""Control A (OpenAI): single-shot Responses API with both PDFs and CSV attached."""

from __future__ import annotations

import base64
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
class OpenAIControlRawArm:
    """Single-shot OpenAI Responses API arm (no tools, no Wyrd)."""

    model: str
    corpus: PolicyCorpus

    def __enter__(self) -> OpenAIControlRawArm:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        return None

    def ask(self, question: PolicyQuestion) -> ArmAnswer:
        """Attach all 3 files in one OpenAI Responses call and parse self-reported citations."""
        import openai

        started = time.monotonic()
        try:
            client = openai.OpenAI(api_key=require_api_key("openai"))
            v2_b64 = base64.b64encode(self.corpus.active_pdf_bytes).decode("ascii")
            v1_b64 = base64.b64encode(self.corpus.superseded_pdf_bytes).decode("ascii")
            csv_text = self.corpus.fee_csv_bytes.decode("utf-8")

            resp = client.responses.create(
                model=self.model,
                instructions=(
                    f"{SHARED_SYSTEM_RULES} Return JSON matching the schema with exact "
                    "citations (file, 1-based page or row, and short verbatim quote)."
                ),
                input=[
                    {
                        "role": "user",
                        "content": [
                            {
                                "type": "input_file",
                                "filename": ACTIVE_POLICY_FILE,
                                "file_data": f"data:application/pdf;base64,{v2_b64}",
                            },
                            {
                                "type": "input_file",
                                "filename": SUPERSEDED_POLICY_FILE,
                                "file_data": f"data:application/pdf;base64,{v1_b64}",
                            },
                            {
                                "type": "input_text",
                                "text": (
                                    f"File: {FEE_SCHEDULE_FILE} (row 1 is header, rows 2..51 are data)\n"
                                    f"```csv\n{csv_text}\n```\n\n"
                                    f"Question: {question.question}"
                                ),
                            },
                        ],
                    }
                ],
                reasoning={"effort": "low"},
                max_output_tokens=MAX_OUTPUT_TOKENS,
                text={
                    "format": {
                        "type": "json_schema",
                        "name": "policy_control_answer",
                        "strict": True,
                        "schema": control_json_schema(),
                    }
                },
            )
            payload = parse_control_json(resp.output_text)
            u = resp.usage
            in_tok = int(getattr(u, "input_tokens", 0) or 0)
            out_tok = int(getattr(u, "output_tokens", 0) or 0)
            details = getattr(u, "input_tokens_details", None)
            cached = int(getattr(details, "cached_tokens", 0) or 0) if details is not None else None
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
