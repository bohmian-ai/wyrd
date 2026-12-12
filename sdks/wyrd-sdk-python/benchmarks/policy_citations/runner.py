"""CLI runner for the Policy Citation & Hallucination Benchmark.

Usage (via ``mise run bench:policy-citations``):
    mise run bench:policy-citations -- \\
        --models gpt-6-luna --arms control_raw,control_tools,wyrd_cited \\
        --trials 1 --max-budget-usd 0.50
"""

from __future__ import annotations

import argparse
import json
from contextlib import ExitStack
from datetime import UTC, datetime
from pathlib import Path
from typing import cast

from .arms import MODEL_PROVIDERS, PolicyArm, create_arm
from .corpus import CORPUS_GENERATION, generate_policy_corpus
from .grader import ArmName, GradedTrial, grade_answer, render_markdown_summary

ALL_ARMS: tuple[ArmName, ...] = ("control_raw", "control_tools", "wyrd_cited")


def _default_output_dir() -> Path:
    repo_root = Path(__file__).resolve().parents[4]
    stamp = datetime.now(UTC).strftime("%Y%m%dT%H%M%SZ")
    return repo_root / "target" / "benchmarks" / "policy_citations" / stamp


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run the Wyrd Policy Citations benchmark.")
    parser.add_argument(
        "--models",
        default="gpt-6-luna",
        help="Comma-separated models (gpt-6-luna,claude-haiku-5-5,gemini-3.8-flash).",
    )
    parser.add_argument(
        "--arms",
        default=",".join(ALL_ARMS),
        help="Comma-separated arms (control_raw,control_tools,wyrd_cited).",
    )
    parser.add_argument("--trials", type=int, default=1, help="Independent trials per question.")
    parser.add_argument(
        "--questions",
        default="",
        help="Optional comma-separated question ID prefixes to filter (empty = all).",
    )
    parser.add_argument(
        "--max-budget-usd",
        type=float,
        default=1.0,
        help="Hard cumulative known-USD budget cap; halts cleanly before exceeding.",
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        default=None,
        help="Directory for incremental results.jsonl, transcripts/ and summary.md.",
    )
    args = parser.parse_args(argv)

    models = [m.strip() for m in args.models.split(",") if m.strip()]
    for m in models:
        if m not in MODEL_PROVIDERS:
            raise SystemExit(f"unsupported model {m!r}; choose from {sorted(MODEL_PROVIDERS)}")
    arms = [cast(ArmName, a.strip()) for a in args.arms.split(",") if a.strip()]
    for a in arms:
        if a not in ALL_ARMS:
            raise SystemExit(f"unsupported arm {a!r}; choose from {ALL_ARMS}")
    assert args.trials >= 1, "--trials must be >= 1"

    corpus = generate_policy_corpus()
    q_filters = [q.strip() for q in args.questions.split(",") if q.strip()]
    questions = (
        tuple(q for q in corpus.questions if any(q.id.startswith(f) for f in q_filters))
        if q_filters
        else corpus.questions
    )
    if not questions:
        raise SystemExit(f"no questions matched --questions={args.questions!r}")

    out_dir = args.output_dir or _default_output_dir()
    out_dir.mkdir(parents=True, exist_ok=True)
    jsonl_path = out_dir / "results.jsonl"
    summary_path = out_dir / "summary.md"

    graded: list[GradedTrial] = []
    spent_usd = 0.0

    # Every arm answers a question before the next question starts, so a budget stop
    # still leaves the same question set for each arm.
    for model in models:
        with ExitStack() as stack:
            sessions: dict[ArmName, PolicyArm] = {
                arm: stack.enter_context(create_arm(arm, model, corpus)) for arm in arms
            }
            trials = [(t, q) for t in range(1, args.trials + 1) for q in questions]
            for trial, question in trials:
                if spent_usd >= args.max_budget_usd:
                    print(
                        f"BUDGET CAP REACHED (${spent_usd:.4f} >= ${args.max_budget_usd:.4f}); "
                        "stopping cleanly."
                    )
                    break
                for arm in arms:
                    ans = sessions[arm].ask(question)
                    record = grade_answer(corpus, question, ans, model=model, arm=arm, trial=trial)
                    graded.append(record)
                    if record.cost_usd is not None:
                        spent_usd += record.cost_usd
                    with jsonl_path.open("a", encoding="utf-8") as fh:
                        fh.write(json.dumps(record.to_json_dict(), sort_keys=True) + "\n")
                    transcript_path = (
                        out_dir / "transcripts" / model / arm / f"{question.id}-t{trial}.json"
                    )
                    transcript_path.parent.mkdir(parents=True, exist_ok=True)
                    transcript_path.write_text(
                        json.dumps(
                            {"error": ans.error, "transcript": ans.transcript},
                            indent=2,
                            default=str,
                        ),
                        encoding="utf-8",
                    )

                    tag = "PASS" if record.overall_pass else "FAIL"
                    cost_txt = f"${record.cost_usd:.5f}" if record.cost_usd is not None else "n/a"
                    print(
                        f"[{tag}] model={model} arm={arm} t={trial} {question.id} "
                        f"ans={record.observed_answer!r} (exp={record.expected_answer!r}) "
                        f"cit_valid={record.citations_valid} cit_ground={record.citations_grounded} "
                        f"halluc={record.hallucinated} turns={record.turns} "
                        f"tools={list(record.tool_calls)} in={record.input_tokens} "
                        f"cost={cost_txt} t={record.elapsed_seconds:.2f}s"
                        + (f" err={record.error}" if record.error else "")
                    )
        if spent_usd >= args.max_budget_usd:
            break

    md = (
        f"Corpus generation: `{CORPUS_GENERATION}`; arms: {', '.join(arms)}; "
        f"questions: {len(questions)}; trials: {args.trials}\n\n" + render_markdown_summary(graded)
    )
    summary_path.write_text(md + "\n", encoding="utf-8")
    print("\n" + md)
    print(f"\nSaved results to {jsonl_path} and {summary_path} (total known USD: ${spent_usd:.4f})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
