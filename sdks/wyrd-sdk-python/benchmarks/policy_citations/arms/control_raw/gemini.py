"""Control A (Gemini): single-shot GenerateContent API with both PDFs and CSV attached."""

from __future__ import annotations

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
class GeminiControlRawArm:
    """Single-shot Gemini GenerateContent API arm (no tools, no Wyrd)."""

    model: str
    corpus: PolicyCorpus

    def __enter__(self) -> GeminiControlRawArm:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        return None

    def ask(self, question: PolicyQuestion) -> ArmAnswer:
        """Attach all 3 files in one Gemini GenerateContent call and parse citations."""
        from google import genai
        from google.genai import types

        started = time.monotonic()
        try:
            client = genai.Client(api_key=require_api_key("gemini"))
            csv_text = self.corpus.fee_csv_bytes.decode("utf-8")
            resp = client.models.generate_content(
                model=self.model,
                contents=[
                    types.Part.from_bytes(
                        data=self.corpus.active_pdf_bytes, mime_type="application/pdf"
                    ),
                    types.Part.from_bytes(
                        data=self.corpus.superseded_pdf_bytes, mime_type="application/pdf"
                    ),
                    (
                        f"PDF 1 is {ACTIVE_POLICY_FILE}. PDF 2 is {SUPERSEDED_POLICY_FILE}.\n"
                        f"File: {FEE_SCHEDULE_FILE}\n```csv\n{csv_text}\n```\n\n"
                        f"Question: {question.question}"
                    ),
                ],
                config=types.GenerateContentConfig(
                    system_instruction=SHARED_SYSTEM_RULES,
                    response_mime_type="application/json",
                    response_json_schema=control_json_schema(),
                    max_output_tokens=MAX_OUTPUT_TOKENS,
                ),
            )
            payload = parse_control_json(resp.text or "")
            um = resp.usage_metadata
            in_tok = int(getattr(um, "prompt_token_count", 0) or 0)
            out_tok = int(getattr(um, "candidates_token_count", 0) or 0)
            cached = int(getattr(um, "cached_content_token_count", 0) or 0)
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
