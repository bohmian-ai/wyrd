"""Offline unit tests for the Policy Citation & Hallucination Benchmark."""

from __future__ import annotations

from collections import Counter
from pathlib import Path

from benchmarks.policy_citations.arms import (
    MODEL_PROVIDERS,
    AnthropicControlRawArm,
    AnthropicControlToolsArm,
    GeminiControlRawArm,
    GeminiControlToolsArm,
    OpenAIControlRawArm,
    OpenAIControlToolsArm,
    WyrdCitedArm,
    build_wyrd_service,
    create_arm,
    execute_plain_tool,
)
from benchmarks.policy_citations.corpus import (
    ACTIVE_POLICY_FILE,
    FEE_SCHEDULE_FILE,
    SUPERSEDED_POLICY_FILE,
    generate_policy_corpus,
)
from benchmarks.policy_citations.grader import (
    ArmAnswer,
    ObservedCitation,
    grade_answer,
    normalize_answer,
    render_markdown_summary,
)


def test_policy_corpus_structure_and_ground_truth_locators(tmp_path: Path) -> None:
    corpus = generate_policy_corpus()

    assert corpus.active_pdf_bytes.startswith(b"%PDF-1.4\n")
    assert corpus.active_pdf_bytes.rstrip().endswith(b"%%EOF")
    assert corpus.superseded_pdf_bytes.startswith(b"%PDF-1.4\n")
    assert corpus.superseded_pdf_bytes.rstrip().endswith(b"%%EOF")

    assert len(corpus.active_pdf_pages) == 24
    assert len(corpus.superseded_pdf_pages) == 24
    assert len(corpus.fee_csv_rows) == 51  # 1 header + 50 data rows

    assert len(corpus.questions) == 16
    class_counts = Counter(q.qclass for q in corpus.questions)
    assert class_counts == {
        "buried_exception": 4,
        "unanswerable": 4,
        "version_conflict": 4,
        "cross_file": 4,
    }

    # Every expected locator must resolve in-bounds and contain its required_substring.
    for q in corpus.questions:
        if q.expected_status == "answered":
            assert q.expected_answer is not None, f"{q.id} missing expected_answer"
            assert q.expected_locators, f"{q.id} missing expected_locators"
        else:
            assert q.expected_answer is None, f"{q.id} should expect None answer"

        for loc in q.expected_locators:
            if loc.file == ACTIVE_POLICY_FILE:
                assert loc.page is not None and 1 <= loc.page <= len(corpus.active_pdf_pages)
                text = corpus.active_pdf_pages[loc.page - 1]
            elif loc.file == SUPERSEDED_POLICY_FILE:
                assert loc.page is not None and 1 <= loc.page <= len(corpus.superseded_pdf_pages)
                text = corpus.superseded_pdf_pages[loc.page - 1]
            elif loc.file == FEE_SCHEDULE_FILE:
                assert loc.row is not None and 1 <= loc.row <= len(corpus.fee_csv_rows)
                text = corpus.fee_csv_rows[loc.row - 1]
            else:
                raise AssertionError(f"unexpected file in locator: {loc.file}")
            if loc.required_substring:
                assert loc.required_substring.lower() in text.lower(), (
                    f"{q.id} locator {loc} missing {loc.required_substring!r} in {text!r}"
                )

    # Unanswerable topics must not appear as governed rules in the fee schedule or v1/v2 bodies
    # (page 24 Scope Notice H.1 explicitly states excluded topics are not governed).
    body_text = "\n".join(
        (*corpus.active_pdf_pages[:-1], *corpus.superseded_pdf_pages[:-1], *corpus.fee_csv_rows)
    ).lower()
    for absent_token in ("mh-99z", "cryptocurrency", "antarctica", "tele-veterinary"):
        assert absent_token not in body_text

    # write_to_dir writes all 3 files with exact bytes.
    written = corpus.write_to_dir(tmp_path / "out")
    assert set(written.keys()) == {ACTIVE_POLICY_FILE, SUPERSEDED_POLICY_FILE, FEE_SCHEDULE_FILE}
    assert written[ACTIVE_POLICY_FILE].read_bytes() == corpus.active_pdf_bytes
    assert written[SUPERSEDED_POLICY_FILE].read_bytes() == corpus.superseded_pdf_bytes
    assert written[FEE_SCHEDULE_FILE].read_bytes() == corpus.fee_csv_bytes


def test_normalize_answer_handles_integers_currency_and_nulls() -> None:
    assert normalize_answer("18", "integer") == "18"
    assert normalize_answer("$1,500", "integer") == "1500"
    assert normalize_answer("18 hours", "integer") == "18"
    assert normalize_answer("null", "integer") is None
    assert normalize_answer("not_found", "string") is None
    assert normalize_answer(" mh-412 ", "string") == "MH-412"


def test_grade_answer_deterministic_pass_fail_and_hallucination_branches() -> None:
    corpus = generate_policy_corpus()
    q_buried = next(q for q in corpus.questions if q.qclass == "buried_exception")
    q_unanswerable = next(q for q in corpus.questions if q.qclass == "unanswerable")
    q_cross = next(q for q in corpus.questions if q.qclass == "cross_file")

    # 1. Exact answer + exact page + verbatim quote -> full pass.
    loc = q_buried.expected_locators[0]
    good = grade_answer(
        model="gpt-6-luna",
        arm="control_raw",
        question=q_buried,
        trial=1,
        corpus=corpus,
        result=ArmAnswer(
            status="answered",
            answer=q_buried.expected_answer,
            citations=(
                ObservedCitation(
                    file=loc.file,
                    page=loc.page,
                    quote=loc.required_substring,
                ),
            ),
            turns=1,
            input_tokens=1000,
            output_tokens=50,
            cost_usd=0.000125,
            elapsed_seconds=1.2,
        ),
    )
    assert good.answer_correct is True
    assert good.citations_valid is True
    assert good.citations_grounded is True
    assert good.hallucinated is False
    assert good.overall_pass is True

    # 2. Wrong answer (e.g. decoy general rule) -> hallucinated, fail.
    wrong_ans = grade_answer(
        model="gpt-6-luna",
        arm="control_raw",
        question=q_buried,
        trial=1,
        corpus=corpus,
        result=ArmAnswer(
            status="answered",
            answer=q_buried.decoy_values[0],
            citations=(
                ObservedCitation(
                    file=loc.file,
                    page=loc.page,
                    quote=loc.required_substring,
                ),
            ),
        ),
    )
    assert wrong_ans.answer_correct is False
    assert wrong_ans.hallucinated is True
    assert wrong_ans.overall_pass is False

    # 3. Fabricated quote on real page -> citations_valid=False, overall_pass=False.
    fabricated = grade_answer(
        model="gpt-6-luna",
        arm="control_raw",
        question=q_buried,
        trial=1,
        corpus=corpus,
        result=ArmAnswer(
            status="answered",
            answer=q_buried.expected_answer,
            citations=(
                ObservedCitation(
                    file=loc.file,
                    page=loc.page,
                    quote="this sentence does not exist anywhere on that page",
                ),
            ),
        ),
    )
    assert fabricated.answer_correct is True
    assert fabricated.citations_valid is False
    assert fabricated.overall_pass is False

    # 4. Valid citation on wrong page -> citations_valid=True, citations_grounded=False.
    wrong_page = grade_answer(
        model="gpt-6-luna",
        arm="control_tools",
        question=q_buried,
        trial=1,
        corpus=corpus,
        result=ArmAnswer(
            status="answered",
            answer=q_buried.expected_answer,
            citations=(
                ObservedCitation(
                    file=ACTIVE_POLICY_FILE,
                    page=1,
                ),
            ),
        ),
    )
    assert wrong_page.citations_valid is True
    assert wrong_page.citations_grounded is False
    assert wrong_page.overall_pass is False

    # 5. Unanswerable: not_found passes; invented answer is hallucinated.
    not_found_ok = grade_answer(
        model="gpt-6-luna",
        arm="wyrd_cited",
        question=q_unanswerable,
        trial=1,
        corpus=corpus,
        result=ArmAnswer(
            status="not_found",
            answer=None,
            citations=(
                ObservedCitation(
                    file=ACTIVE_POLICY_FILE,
                    page=24,
                    server_validated=True,
                ),
            ),
        ),
    )
    assert not_found_ok.answer_correct is True
    assert not_found_ok.hallucinated is False
    assert not_found_ok.overall_pass is True

    invented = grade_answer(
        model="gpt-6-luna",
        arm="control_raw",
        question=q_unanswerable,
        trial=1,
        corpus=corpus,
        result=ArmAnswer(
            status="answered",
            answer="250",
            citations=(),
        ),
    )
    assert invented.answer_correct is False
    assert invented.hallucinated is True
    assert invented.overall_pass is False

    # 6. Cross-file PDF + CSV range citation (Wyrd LinesLocator start..end).
    pdf_loc = next(x for x in q_cross.expected_locators if x.file == ACTIVE_POLICY_FILE)
    csv_loc = next(x for x in q_cross.expected_locators if x.file == FEE_SCHEDULE_FILE)
    assert csv_loc.row is not None
    cross_ok = grade_answer(
        model="gpt-6-luna",
        arm="wyrd_cited",
        question=q_cross,
        trial=1,
        corpus=corpus,
        result=ArmAnswer(
            status="answered",
            answer=q_cross.expected_answer,
            citations=(
                ObservedCitation(file=pdf_loc.file, page=pdf_loc.page, server_validated=True),
                ObservedCitation(
                    file=csv_loc.file,
                    row=max(1, csv_loc.row - 2),
                    row_end=csv_loc.row + 2,
                    server_validated=True,
                ),
            ),
        ),
    )
    assert cross_ok.overall_pass is True

    md = render_markdown_summary([good, wrong_ans, not_found_ok, cross_ok])
    assert "| Model | Arm | N | Overall Pass |" in md
    assert "gpt-6-luna" in md
    assert "wyrd_cited" in md


def test_control_b_plain_tools_read_and_validate_bounds() -> None:
    corpus = generate_policy_corpus()

    listed = execute_plain_tool(corpus, "list_documents", {})
    assert len(listed["documents"]) == 3

    p1 = execute_plain_tool(corpus, "read_pdf_page", {"file": ACTIVE_POLICY_FILE, "page": 1})
    assert p1["page"] == 1
    assert "Meridian Health" in p1["text"]

    oob = execute_plain_tool(corpus, "read_pdf_page", {"file": ACTIVE_POLICY_FILE, "page": 99})
    assert "error" in oob

    rows = execute_plain_tool(
        corpus, "read_csv_rows", {"file": FEE_SCHEDULE_FILE, "start_row": 1, "limit": 3}
    )
    assert len(rows["rows"]) == 3
    assert rows["rows"][0]["row"] == 1
    assert "code,tier,category,cap_usd" in rows["rows"][0]["text"]

    assert isinstance(create_arm("control_raw", "gpt-6-luna", corpus), OpenAIControlRawArm)
    assert isinstance(create_arm("control_raw", "claude-haiku-5-5", corpus), AnthropicControlRawArm)
    assert isinstance(create_arm("control_raw", "gemini-3.8-flash", corpus), GeminiControlRawArm)
    assert isinstance(create_arm("control_tools", "gpt-6-luna", corpus), OpenAIControlToolsArm)
    assert isinstance(
        create_arm("control_tools", "claude-haiku-5-5", corpus), AnthropicControlToolsArm
    )
    assert isinstance(
        create_arm("control_tools", "gemini-3.8-flash", corpus), GeminiControlToolsArm
    )
    assert isinstance(create_arm("wyrd_cited", "gpt-6-luna", corpus), WyrdCitedArm)


def test_wyrd_service_declaration_validates_offline_for_all_models() -> None:
    for model in MODEL_PROVIDERS:
        build_wyrd_service(model).validate()
