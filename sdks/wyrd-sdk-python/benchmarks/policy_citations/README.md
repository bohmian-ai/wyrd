# Policy Citation & Hallucination Benchmark

Compares answer accuracy, citation validity and hallucination across three arms on one synthetic
regulated policy corpus, with deterministic grading and no LLM judge. It reports what it
observes; it does not presuppose a winner.

## Arms

Every arm gets the same three files, the same authored system instruction
(`task.py::SYSTEM_INSTRUCTION`), the same question text (`Question: <question>`), the same
model and the same per-provider reasoning budget. Only protocol, tool declarations and
response-schema transport differ.

| Arm | What it does |
|---|---|
| `control_raw` (Control A) | One provider call with both PDFs and the CSV attached; model-claimed citations. |
| `control_tools` (Control B) | Local tool loop (`list_documents`, `read_pdf_page`, `read_csv_rows`, `search_documents`); model-claimed citations. |
| `wyrd_cited` (Wyrd) | Raw PDFs/CSV uploaded as Artifact Cards and mounted under `/inputs` of a direct Agent check with `tool_names=['fs.search', 'fs.read', 'code.run']` and `citations_required=True`; server-validated citations. |

Each arm is one module: `control_raw.py`, `control_tools.py` and `wyrd_cited.py`. The Control
modules hold one native SDK call per provider; `task.py` holds what every arm shares.

## Corpus (generation `corpus-v2`)

`corpus.py` generates fictional Meridian Health files: `meridian_policy_v2.pdf` (the policy in
force, labelled v2.0), `meridian_policy_v1.pdf` (superseded, v1.0) and
`meridian_fee_schedule_v2.csv`. Corpus generation v2 is unrelated to the policy's v2.0 label. It
has dense pages, neutral section titles, no page-1 table of contents and no hints in question
text. Its 25 questions cover buried exceptions, near-miss lexical distractors, partial-override
amendments, version conflicts, cross-file PDF + CSV lookups, false premises and absent facts.
Offline tests parse the generated PDF and CSV bytes and check every locator and quote against them.

## Grading

`grader.py` scores each answer:

- `answer_correct`: the normalized value matches exactly, or the answer is `not_found` when it should be.
- `citations_valid`: every cited file and page/row exists and every Control quote occurs there; Wyrd has zero rejected citations.
- `citations_grounded`: the citations cover every ground-truth locator.
- `hallucinated`: the arm answered a `not_found` question, gave a wrong answer, or cited invalid evidence.
- `overall_pass`: all of the above hold.

## Running

```bash
# Offline (no API keys, no Postgres), from sdks/wyrd-sdk-python
mise exec -- uv run python -m pytest -q tests/unit/test_policy_citations_benchmark.py

# Live three-arm pilot, hard-capped by known USD spend
mise run bench:policy-citations -- --models gpt-6-luna --arms control_raw,control_tools,wyrd_cited --trials 1 --max-budget-usd 0.50
```

The runner asks every arm a question before moving on, so a budget stop leaves the same question
set for each arm. Output goes to `target/benchmarks/policy_citations/<timestamp>/`:
`results.jsonl` (one graded trial per line, with tool calls), `summary.md`, and
`transcripts/<model>/<arm>/<question>-t<trial>.json` (Control final text and tool trace; Wyrd
`Execution.details()`, including each tool call and the evidence declarations).
