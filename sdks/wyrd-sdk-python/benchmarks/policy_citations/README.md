# Policy Citation & Hallucination Benchmark

Measures whether Wyrd's chunked document reading + `citations_required=True` deterministic citation validation improves answer accuracy and reduces hallucination compared to raw provider API calls and plain tool-calling agents.

## Layout & Three Arms (Apples-to-Apples)

Every arm receives the **exact same 3 files, question text, model, and low reasoning budget** behind one `PolicyArm` context-manager interface (`ask(question) -> ArmAnswer`). Control A and Control B are split per provider so each provider's native SDK boilerplate is standalone and easy to read; Wyrd stays a single shared file that only swaps the provider/model:

```text
benchmarks/policy_citations/
├── corpus.py                   # synthetic policy pack + 16 ground-truth Q&As
├── grader.py                   # 100% deterministic scorer + Markdown table
├── runner.py                   # thin CLI loop over `create_arm(...)`
└── arms/
    ├── __init__.py             # PolicyArm protocol + create_arm() factory
    ├── common.py               # shared schemas, rules, API key lookup, cost estimator
    ├── control_raw/            # Control A: single-shot raw provider API
    │   ├── openai.py
    │   ├── anthropic.py
    │   └── gemini.py
    ├── control_tools/          # Control B: plain local tool loop (no citation gate)
    │   ├── tools.py            # list_documents, read_pdf_page, read_csv_rows
    │   ├── openai.py
    │   ├── anthropic.py
    │   └── gemini.py
    └── wyrd_cited.py           # Experiment: one shared Wyrd setup (citations_required=True)
```

## Corpus & 100% Deterministic Grading (Zero LLM-as-Judge)

- **`corpus.py`**: Contamination-free synthetic healthcare compliance pack ("Meridian Health"):
  - `meridian_policy_v2.pdf` (24-page active v2.0 policy)
  - `meridian_policy_v1.pdf` (24-page superseded v1.0 decoy policy)
  - `meridian_fee_schedule_v2.csv` (50-row fee/threshold schedule)
  - **16 typed Q&A pairs**: 4 buried exceptions, 4 unanswerable/absent, 4 version conflicts (v1 vs v2), and 4 cross-file (PDF + CSV).
- **`grader.py`**: Pure Python scoring with no LLM calls:
  - `answer_correct`: exact normalized value match (`integer`, `string`, or `not_found`).
  - `citations_valid`: every cited file, page/row, and quote actually exists in the corpus (and `rejected_citations == 0` in Wyrd).
  - `citations_grounded`: citations cover every ground-truth locator for the question.
  - `hallucinated`: invented an answer on `not_found`, answered wrongly, or fabricated a citation.
  - `overall_pass`: `answer_correct and citations_valid and citations_grounded and not hallucinated`.

## Running

```bash
# Offline unit tests (zero API keys, zero Postgres)
cd sdks/wyrd-sdk-python && uv run python -m pytest -q tests/unit/test_policy_citations_benchmark.py

# Live gpt-6-luna 3-arm pilot (~$0.10, hard-capped at $0.50)
mise run bench:policy-citations -- --models gpt-6-luna --arms control_raw,control_tools,wyrd_cited --trials 1 --max-budget-usd 0.50
```

Outputs are checkpointed incrementally to `target/benchmarks/policy_citations/<timestamp>/` (`results.jsonl` and `summary.md`).
