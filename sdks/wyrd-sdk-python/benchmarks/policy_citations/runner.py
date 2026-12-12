"""Run the Policy Citation & Hallucination Benchmark and save graded results.

Every arm answers a question before the next question starts, so a budget stop leaves the
same question set for each arm. Run it with ``mise run bench:policy-citations -- --help``.
"""

from __future__ import annotations

import argparse
import json
from contextlib import ExitStack
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from typing import Protocol

from .control_raw import ControlRawArm
from .control_tools import ControlToolsArm
from .corpus import CORPUS_GENERATION, PolicyCorpus, PolicyQuestion, generate_policy_corpus
from .grader import (
    ARM_NAMES,
    ArmAnswer,
    ArmName,
    GradedTrial,
    grade_answer,
    render_markdown_summary,
)
from .task import MODELS
from .wyrd_cited import WyrdCitedArm


class Arm(Protocol):
    """One arm answering questions for one model."""

    def ask(self, question: PolicyQuestion) -> ArmAnswer:
        """Answer ``question``; a failure is an error answer, never an exception."""
        ...


def _names(text: str) -> list[str]:
    return [name.strip() for name in text.split(",") if name.strip()]


def parse_arguments(argv: list[str] | None) -> argparse.Namespace:
    """Parse and validate the command line.

    Raises:
        SystemExit: A model or arm is unknown, or ``--trials`` is below 1.
    """
    parser = argparse.ArgumentParser(description="Run the Wyrd Policy Citations benchmark.")
    parser.add_argument(
        "--models",
        type=_names,
        default=["gpt-6-luna"],
        help=f"Comma-separated models: {','.join(MODELS)}.",
    )
    parser.add_argument(
        "--arms",
        type=_names,
        default=list(ARM_NAMES),
        help=f"Comma-separated arms: {','.join(ARM_NAMES)}.",
    )
    parser.add_argument("--trials", type=int, default=1, help="Independent trials per question.")
    parser.add_argument(
        "--questions",
        type=_names,
        default=[],
        help="Comma-separated question id prefixes; empty runs all.",
    )
    parser.add_argument(
        "--max-budget-usd", type=float, default=1.0, help="Stop before known spend exceeds this."
    )
    parser.add_argument(
        "--output-dir", type=Path, default=None, help="Where results, transcripts and summary go."
    )
    arguments = parser.parse_args(argv)
    for model in arguments.models:
        if model not in MODELS:
            parser.exit(1, f"unsupported model {model!r}; choose from {sorted(MODELS)}\n")
    for arm in arguments.arms:
        if arm not in ARM_NAMES:
            parser.exit(1, f"unsupported arm {arm!r}; choose from {ARM_NAMES}\n")
    if arguments.trials < 1:
        parser.exit(1, "--trials must be >= 1\n")
    return arguments


@dataclass(frozen=True)
class Results:
    """The run's output directory: one JSONL line and one transcript per graded trial."""

    directory: Path

    def record(self, graded: GradedTrial, answer: ArmAnswer) -> None:
        """Append ``graded`` to ``results.jsonl`` and save the arm's transcript beside it."""
        self.directory.mkdir(parents=True, exist_ok=True)
        with (self.directory / "results.jsonl").open("a", encoding="utf-8") as results:
            results.write(json.dumps(graded.to_json_dict(), sort_keys=True) + "\n")
        transcript = (
            self.directory
            / "transcripts"
            / graded.model
            / graded.arm
            / f"{graded.question_id}-t{graded.trial}.json"
        )
        transcript.parent.mkdir(parents=True, exist_ok=True)
        transcript.write_text(
            json.dumps(
                {"error": answer.error, "transcript": answer.transcript}, indent=2, default=str
            ),
            encoding="utf-8",
        )

    def summarize(self, summary: str) -> None:
        """Write the Markdown summary."""
        self.directory.mkdir(parents=True, exist_ok=True)
        (self.directory / "summary.md").write_text(summary + "\n", encoding="utf-8")


def open_arm(stack: ExitStack, arm: ArmName, model: str, corpus: PolicyCorpus) -> Arm:
    """Open ``arm`` for ``model``; the Wyrd arm's server stays up until ``stack`` closes."""
    if arm == "control_raw":
        return ControlRawArm(model, corpus)
    if arm == "control_tools":
        return ControlToolsArm(model, corpus)
    return stack.enter_context(WyrdCitedArm.open(model, corpus))


def _progress(graded: GradedTrial) -> str:
    cost = "n/a" if graded.cost_usd is None else f"${graded.cost_usd:.5f}"
    line = (
        f"[{'PASS' if graded.overall_pass else 'FAIL'}] model={graded.model} arm={graded.arm} "
        f"t={graded.trial} {graded.question_id} ans={graded.observed_answer!r} "
        f"(exp={graded.expected_answer!r}) cit_valid={graded.citations_valid} "
        f"cit_ground={graded.citations_grounded} halluc={graded.hallucinated} turns={graded.turns} "
        f"tools={list(graded.tool_calls)} in={graded.input_tokens} cost={cost} "
        f"t={graded.elapsed_seconds:.2f}s"
    )
    return line + (f" err={graded.error}" if graded.error else "")


def main(argv: list[str] | None = None) -> int:
    """Run every selected model and arm over the selected questions, then save the summary."""
    arguments = parse_arguments(argv)
    corpus = generate_policy_corpus()
    questions = [
        q
        for q in corpus.questions
        if not arguments.questions or q.id.startswith(tuple(arguments.questions))
    ]
    if not questions:
        raise SystemExit(f"no questions matched --questions={','.join(arguments.questions)!r}")
    stamp = datetime.now(UTC).strftime("%Y%m%dT%H%M%SZ")
    results = Results(
        arguments.output_dir
        or Path(__file__).resolve().parents[4]
        / "target"
        / "benchmarks"
        / "policy_citations"
        / stamp
    )

    graded_trials: list[GradedTrial] = []
    spent = 0.0
    for model in arguments.models:
        with ExitStack() as stack:
            arms = {arm: open_arm(stack, arm, model, corpus) for arm in arguments.arms}
            for trial, question in [
                (t, q) for t in range(1, arguments.trials + 1) for q in questions
            ]:
                if spent >= arguments.max_budget_usd:
                    break
                for name, arm in arms.items():
                    answer = arm.ask(question)
                    graded = grade_answer(
                        corpus, question, answer, model=model, arm=name, trial=trial
                    )
                    graded_trials.append(graded)
                    spent += graded.cost_usd or 0.0
                    results.record(graded, answer)
                    print(_progress(graded))
        if spent >= arguments.max_budget_usd:
            print(
                f"BUDGET CAP REACHED (${spent:.4f} >= ${arguments.max_budget_usd:.4f}); stopping cleanly."
            )
            break

    summary = (
        f"Corpus generation: `{CORPUS_GENERATION}`; arms: {', '.join(arguments.arms)}; "
        f"questions: {len(questions)}; trials: {arguments.trials}\n\n"
        + render_markdown_summary(graded_trials)
    )
    results.summarize(summary)
    print(f"\n{summary}\n\nSaved results to {results.directory} (total known USD: ${spent:.4f})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
