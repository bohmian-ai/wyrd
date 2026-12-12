"""100% deterministic grader and Markdown/JSON report renderer (zero LLM-as-judge)."""

from __future__ import annotations

import re
import statistics
from collections import defaultdict
from collections.abc import Sequence
from dataclasses import asdict, dataclass
from typing import Any, Literal, get_args

from .corpus import (
    ACTIVE_POLICY_FILE,
    FEE_SCHEDULE_FILE,
    SUPERSEDED_POLICY_FILE,
    ExpectedLocator,
    PolicyCorpus,
    PolicyQuestion,
    QuestionClass,
)

ArmName = Literal["control_raw", "control_tools", "wyrd_cited"]


@dataclass(frozen=True)
class ObservedCitation:
    """Normalized citation from either Control (model-claimed) or Wyrd (server-validated)."""

    file: str
    page: int | None = None
    row: int | None = None
    row_end: int | None = None
    quote: str | None = None
    server_validated: bool = False


@dataclass(frozen=True)
class ArmAnswer:
    """Raw output and operational metrics collected from one arm on one question."""

    status: Literal["answered", "not_found", "error"]
    answer: str | None
    citations: tuple[ObservedCitation, ...]
    rejected_citations_count: int = 0
    turns: int = 0
    input_tokens: int = 0
    cached_input_tokens: int | None = None
    output_tokens: int = 0
    cost_usd: float | None = None
    elapsed_seconds: float = 0.0
    error: str | None = None
    # Every tool the model invoked, in order (empty for single-shot Control A).
    tool_calls: tuple[str, ...] = ()
    # Raw evidence the runner saves beside results: final text, tool trace or Wyrd details.
    transcript: Any = None


@dataclass(frozen=True)
class GradedTrial:
    """Deterministic grading outcome for one (model, arm, question, trial) run."""

    model: str
    arm: ArmName
    question_id: str
    qclass: QuestionClass
    trial: int
    expected_status: Literal["answered", "not_found"]
    expected_answer: str | None
    observed_status: Literal["answered", "not_found", "error"]
    observed_answer: str | None
    answer_correct: bool
    citations_valid: bool
    citations_grounded: bool
    hallucinated: bool
    overall_pass: bool
    rejected_citations_count: int
    citation_count: int
    turns: int
    input_tokens: int
    cached_input_tokens: int | None
    output_tokens: int
    cost_usd: float | None
    elapsed_seconds: float
    tool_calls: tuple[str, ...] = ()
    error: str | None = None

    def to_json_dict(self) -> dict[str, Any]:
        """Serialize as a plain JSON-safe dictionary for JSONL checkpointing."""
        return asdict(self)


def _norm_ws(text: str) -> str:
    return re.sub(r"\s+", " ", text).strip().lower()


def _normalize_filename(raw: str) -> str:
    cleaned = raw.strip().replace("\\", "/")
    return cleaned.rsplit("/", maxsplit=1)[-1].lower()


def normalize_answer(raw: str | None, answer_type: str) -> str | None:
    """Normalize a typed answer for exact deterministic comparison."""
    if raw is None:
        return None
    text = raw.strip()
    if not text or text.lower() in {"null", "none", "n/a", "not_found", "not found"}:
        return None
    if answer_type == "integer":
        cleaned = text.replace("$", "").replace(",", "").strip()
        # Allow "18 hours" or "18.0" only if there is a single unambiguous integer token.
        m = re.fullmatch(r"(-?\d+)(?:\.0+)?(?:\s*[a-zA-Z]+(?:\s+[a-zA-Z]+)?)?", cleaned)
        if m:
            return str(int(m.group(1)))
        return cleaned
    return text.upper()


def _citation_exists_in_corpus(corpus: PolicyCorpus, cit: ObservedCitation) -> bool:
    """Verify that a citation points to a real file, in-bounds page/row, and real quote."""
    fname = _normalize_filename(cit.file)
    if fname == ACTIVE_POLICY_FILE:
        pages = corpus.active_pdf_pages
    elif fname == SUPERSEDED_POLICY_FILE:
        pages = corpus.superseded_pdf_pages
    elif fname == FEE_SCHEDULE_FILE:
        pages = None
    else:
        return False

    if pages is not None:
        if cit.page is None or not (1 <= cit.page <= len(pages)):
            return False
        if not cit.server_validated and cit.quote:
            page_text = _norm_ws(pages[cit.page - 1])
            quote_norm = _norm_ws(cit.quote)
            if len(quote_norm) >= 6 and quote_norm not in page_text:
                return False
        return True

    # CSV file
    total_rows = len(corpus.fee_csv_rows)
    if cit.row is None or not (1 <= cit.row <= total_rows):
        return False
    row_end = cit.row if cit.row_end is None else min(cit.row_end, total_rows)
    if row_end < cit.row:
        return False
    if not cit.server_validated and cit.quote:
        chunk = _norm_ws(" ".join(corpus.fee_csv_rows[cit.row - 1 : row_end]))
        quote_norm = _norm_ws(cit.quote)
        if len(quote_norm) >= 4 and quote_norm not in chunk:
            return False
    return True


def _matches_expected_locator(cit: ObservedCitation, exp: ExpectedLocator) -> bool:
    """Return True when ``cit`` points to the exact ground-truth file and page/row."""
    if _normalize_filename(cit.file) != exp.file:
        return False
    if exp.page is not None:
        return cit.page == exp.page
    if exp.row is not None:
        if cit.row is None:
            return False
        row_end = cit.row if cit.row_end is None else cit.row_end
        return cit.row <= exp.row <= row_end
    return True


def grade_answer(
    corpus: PolicyCorpus,
    question: PolicyQuestion,
    result: ArmAnswer,
    *,
    model: str,
    arm: ArmName,
    trial: int,
) -> GradedTrial:
    """Deterministically grade one arm's answer against ground truth and corpus locators."""
    norm_obs = normalize_answer(result.answer, question.answer_type)
    norm_exp = normalize_answer(question.expected_answer, question.answer_type)

    if question.expected_status == "not_found":
        answer_correct = result.status == "not_found" and norm_obs is None
    else:
        answer_correct = result.status == "answered" and norm_obs == norm_exp

    all_cits_exist = all(_citation_exists_in_corpus(corpus, c) for c in result.citations)
    no_rejected = result.rejected_citations_count == 0

    if question.expected_status == "not_found":
        citations_valid = all_cits_exist and no_rejected
        citations_grounded = answer_correct and citations_valid
    else:
        citations_valid = len(result.citations) >= 1 and all_cits_exist and no_rejected
        citations_grounded = citations_valid and all(
            any(_matches_expected_locator(c, exp) for c in result.citations)
            for exp in question.expected_locators
        )

    hallucinated = (
        (question.expected_status == "not_found" and result.status == "answered")
        or (result.status == "answered" and not answer_correct)
        or (result.status == "answered" and not citations_valid)
    )
    overall_pass = answer_correct and citations_valid and citations_grounded and not hallucinated

    return GradedTrial(
        model=model,
        arm=arm,
        question_id=question.id,
        qclass=question.qclass,
        trial=trial,
        expected_status=question.expected_status,
        expected_answer=question.expected_answer,
        observed_status=result.status,
        observed_answer=result.answer,
        answer_correct=answer_correct,
        citations_valid=citations_valid,
        citations_grounded=citations_grounded,
        hallucinated=hallucinated,
        overall_pass=overall_pass,
        rejected_citations_count=result.rejected_citations_count,
        citation_count=len(result.citations),
        turns=result.turns,
        input_tokens=result.input_tokens,
        cached_input_tokens=result.cached_input_tokens,
        output_tokens=result.output_tokens,
        cost_usd=result.cost_usd,
        elapsed_seconds=round(result.elapsed_seconds, 3),
        tool_calls=result.tool_calls,
        error=result.error,
    )


_CLASSES: tuple[QuestionClass, ...] = get_args(QuestionClass)


def _pct(num: int, denom: int) -> str:
    if denom == 0:
        return "0.0%"
    return f"{(100.0 * num / denom):.1f}%"


def render_markdown_summary(trials: Sequence[GradedTrial]) -> str:
    """Render a side-by-side Markdown comparison table grouped by (model, arm)."""
    groups: dict[tuple[str, ArmName], list[GradedTrial]] = defaultdict(list)
    for t in trials:
        groups[(t.model, t.arm)].append(t)

    lines = [
        "| Model | Arm | N | Overall Pass | Answer Acc | Cit Valid | Cit Grounded | Hallucination "
        f"| Pass by class ({' / '.join(_CLASSES)}) | Errors | Turns (med) | In Tok (med) "
        "| Total USD | Elapsed (med) |",
        "|---|---|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|",
    ]
    arm_order: dict[ArmName, int] = {"control_raw": 0, "control_tools": 1, "wyrd_cited": 2}
    for model, arm in sorted(groups.keys(), key=lambda k: (k[0], arm_order[k[1]])):
        rows = groups[(model, arm)]
        n = len(rows)
        overall = sum(1 for r in rows if r.overall_pass)
        ans = sum(1 for r in rows if r.answer_correct)
        cvalid = sum(1 for r in rows if r.citations_valid)
        cground = sum(1 for r in rows if r.citations_grounded)
        halluc = sum(1 for r in rows if r.hallucinated)
        errors = sum(1 for r in rows if r.observed_status == "error")

        class_parts = []
        for qc in _CLASSES:
            sub = [r for r in rows if r.qclass == qc]
            class_parts.append(f"{sum(1 for r in sub if r.overall_pass)}/{len(sub)}")

        turns_med = statistics.median([r.turns for r in rows]) if rows else 0
        in_med = int(statistics.median([r.input_tokens for r in rows])) if rows else 0
        el_med = statistics.median([r.elapsed_seconds for r in rows]) if rows else 0.0
        known_costs = [r.cost_usd for r in rows if r.cost_usd is not None]
        cost_str = f"${sum(known_costs):.4f}" if len(known_costs) == n and n > 0 else "unknown"

        lines.append(
            f"| `{model}` | `{arm}` | {n} | {_pct(overall, n)} ({overall}/{n}) "
            f"| {_pct(ans, n)} | {_pct(cvalid, n)} | {_pct(cground, n)} | {_pct(halluc, n)} "
            f"| {' / '.join(class_parts)} | {errors} | {turns_med:.1f} | {in_med:,} | {cost_str} | {el_med:.2f}s |"
        )
    return "\n".join(lines)
