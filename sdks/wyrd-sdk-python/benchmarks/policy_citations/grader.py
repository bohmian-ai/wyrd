"""100% deterministic grader and Markdown/JSON report renderer (zero LLM-as-judge)."""

from __future__ import annotations

import re
import statistics
from collections import defaultdict
from collections.abc import Callable, Sequence
from dataclasses import asdict, dataclass
from typing import Any, Literal, get_args

from .corpus import (
    FEE_SCHEDULE_FILE,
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


def _citation_exists_in_corpus(corpus: PolicyCorpus, citation: ObservedCitation) -> bool:
    """Whether ``citation`` names a real file and an in-range page or row, and, for a
    model-claimed citation, whether its quote occurs there."""
    file = _normalize_filename(citation.file)
    pages = corpus.pdf_pages(file)
    if pages is not None:
        if citation.page is None or not 1 <= citation.page <= len(pages):
            return False
        return _quote_occurs(citation, pages[citation.page - 1], min_length=6)
    if file != FEE_SCHEDULE_FILE:
        return False
    rows = corpus.fee_csv_rows
    if citation.row is None or not 1 <= citation.row <= len(rows):
        return False
    row_end = citation.row if citation.row_end is None else min(citation.row_end, len(rows))
    if row_end < citation.row:
        return False
    return _quote_occurs(citation, " ".join(rows[citation.row - 1 : row_end]), min_length=4)


def _quote_occurs(citation: ObservedCitation, text: str, *, min_length: int) -> bool:
    """A model-claimed quote of at least ``min_length`` characters must occur in ``text``;
    the server already checked a validated citation's quote."""
    if citation.server_validated or not citation.quote:
        return True
    quote = _norm_ws(citation.quote)
    return len(quote) < min_length or quote in _norm_ws(text)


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


QUESTION_CLASSES: tuple[QuestionClass, ...] = get_args(QuestionClass)
ARM_NAMES: tuple[ArmName, ...] = get_args(ArmName)
"""Every arm, in the order each question is asked of them and the summary lists them."""


def _percent(count: int, total: int) -> str:
    return f"{100.0 * count / total:.1f}%" if total else "0.0%"


def _rate(group: Sequence[GradedTrial], passed: Callable[[GradedTrial], bool]) -> str:
    return _percent(sum(1 for trial in group if passed(trial)), len(group))


def render_markdown_summary(trials: Sequence[GradedTrial]) -> str:
    """One Markdown table row per (model, arm): pass rates, per-class passes and spend."""
    groups: dict[tuple[str, ArmName], list[GradedTrial]] = defaultdict(list)
    for trial in trials:
        groups[(trial.model, trial.arm)].append(trial)

    lines = [
        "| Model | Arm | N | Overall Pass | Answer Acc | Cit Valid | Cit Grounded | Hallucination "
        f"| Pass by class ({' / '.join(QUESTION_CLASSES)}) | Errors | Turns (med) | In Tok (med) "
        "| Total USD | Elapsed (med) |",
        "|---|---|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|",
    ]
    for model, arm in sorted(groups, key=lambda key: (key[0], ARM_NAMES.index(key[1]))):
        group = groups[(model, arm)]
        total = len(group)

        overall = sum(1 for trial in group if trial.overall_pass)
        by_class = " / ".join(
            f"{sum(1 for t in group if t.qclass == qclass and t.overall_pass)}"
            f"/{sum(1 for t in group if t.qclass == qclass)}"
            for qclass in QUESTION_CLASSES
        )
        errors = sum(1 for trial in group if trial.observed_status == "error")
        costs = [trial.cost_usd for trial in group if trial.cost_usd is not None]
        total_cost = f"${sum(costs):.4f}" if len(costs) == total else "unknown"
        turns = statistics.median(trial.turns for trial in group)
        input_tokens = int(statistics.median(trial.input_tokens for trial in group))
        elapsed = statistics.median(trial.elapsed_seconds for trial in group)
        lines.append(
            f"| `{model}` | `{arm}` | {total} | {_percent(overall, total)} ({overall}/{total}) "
            f"| {_rate(group, lambda t: t.answer_correct)} | {_rate(group, lambda t: t.citations_valid)} "
            f"| {_rate(group, lambda t: t.citations_grounded)} | {_rate(group, lambda t: t.hallucinated)} "
            f"| {by_class} | {errors} | {turns:.1f} | {input_tokens:,} | {total_cost} | {elapsed:.2f}s |"
        )
    return "\n".join(lines)
