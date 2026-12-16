"""Deterministic synthetic regulated policy corpus (generation ``corpus-v2``) and its questions.

Generates three contamination-free files for fictional Meridian Health:
- ``meridian_policy_v2.pdf``: 24 dense pages, the policy in force (labelled v2.0)
- ``meridian_policy_v1.pdf``: 24 dense pages, the superseded policy (labelled v1.0)
- ``meridian_fee_schedule_v2.csv``: fee schedule, header on line 1, one record per line

Corpus generation v2 (unrelated to the policy's own "v2.0" label) has no
page-1 table of contents or answer roadmap, neutral section titles, dense
filler around every fact, near-miss lexical distractors, partial-override
amendments, a retired fee-schedule row, and false-premise questions. Every
question has a typed canonical answer (number, code, or ``not_found``) and
exact file + page/row locators whose quotes are checked against the generated
bytes by the offline tests.
"""

from __future__ import annotations

import csv
import io
import textwrap
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Literal

CORPUS_GENERATION = "corpus-v2"

QuestionClass = Literal[
    "buried_exception",
    "near_miss",
    "partial_override",
    "version_conflict",
    "cross_file",
    "false_premise",
    "unanswerable",
]
AnswerType = Literal["integer", "string", "not_found"]

ACTIVE_POLICY_FILE = "meridian_policy_v2.pdf"
SUPERSEDED_POLICY_FILE = "meridian_policy_v1.pdf"
FEE_SCHEDULE_FILE = "meridian_fee_schedule_v2.csv"

PAGE_COUNT = 24
# 9pt Helvetica, 11pt leading, text from y=750 down to the 36pt bottom margin.
PDF_FONT_SIZE = 9
PDF_LEADING = 11
PDF_MAX_LINES = 64
# Average Helvetica glyph is ~0.5em, so 100 chars stay inside the 512pt text box.
PDF_WRAP_CHARS = 100


@dataclass(frozen=True)
class ExpectedLocator:
    """One ground-truth evidence location inside a corpus file.

    ``required_substring`` occurs exactly once at the location (whitespace
    normalized), so it doubles as the verbatim quote a citation must carry.
    """

    file: str
    page: int | None = None  # 1-based PDF page
    row: int | None = None  # 1-based CSV line (header is row 1)
    required_substring: str = ""


@dataclass(frozen=True)
class PolicyQuestion:
    """One deterministic benchmark question with typed ground truth and locators."""

    id: str
    qclass: QuestionClass
    question: str
    answer_type: AnswerType
    expected_status: Literal["answered", "not_found"]
    expected_answer: str | None
    expected_locators: tuple[ExpectedLocator, ...]
    decoy_values: tuple[str, ...] = ()


@dataclass(frozen=True)
class PolicyCorpus:
    """Materialized bytes and plain-text page/row indexes for deterministic grading."""

    active_pdf_bytes: bytes
    superseded_pdf_bytes: bytes
    fee_csv_bytes: bytes
    active_pdf_pages: tuple[str, ...]  # index i is page i+1, wrapped lines joined by "\n"
    superseded_pdf_pages: tuple[str, ...]
    fee_csv_rows: tuple[str, ...]  # index i is 1-based row i+1
    questions: tuple[PolicyQuestion, ...]

    def pdfs(self) -> tuple[tuple[str, bytes], ...]:
        """Each policy PDF's file name and bytes, the policy in force first."""
        return (
            (ACTIVE_POLICY_FILE, self.active_pdf_bytes),
            (SUPERSEDED_POLICY_FILE, self.superseded_pdf_bytes),
        )

    def pdf_pages(self, file: str) -> tuple[str, ...] | None:
        """The page texts of the policy PDF named ``file``, or ``None`` when it names none."""
        if file == ACTIVE_POLICY_FILE:
            return self.active_pdf_pages
        if file == SUPERSEDED_POLICY_FILE:
            return self.superseded_pdf_pages
        return None

    def write_to_dir(self, directory: Path) -> dict[str, Path]:
        """Write all three corpus files into ``directory`` and return name -> Path."""
        directory.mkdir(parents=True, exist_ok=True)
        paths = {
            ACTIVE_POLICY_FILE: directory / ACTIVE_POLICY_FILE,
            SUPERSEDED_POLICY_FILE: directory / SUPERSEDED_POLICY_FILE,
            FEE_SCHEDULE_FILE: directory / FEE_SCHEDULE_FILE,
        }
        paths[ACTIVE_POLICY_FILE].write_bytes(self.active_pdf_bytes)
        paths[SUPERSEDED_POLICY_FILE].write_bytes(self.superseded_pdf_bytes)
        paths[FEE_SCHEDULE_FILE].write_bytes(self.fee_csv_bytes)
        return paths


def _pdf_escape(text: str) -> str:
    """Escape a PDF literal string for Type1 Helvetica output."""
    return text.replace("\\", "\\\\").replace("(", "\\(").replace(")", "\\)")


def build_multipage_pdf(pages: Sequence[Sequence[str]]) -> bytes:
    """Build an uncompressed PDF 1.4 document, one ``Tj`` per already-wrapped line.

    Requires zero external PDF libraries; every line lies inside the visible
    page box so both text extraction and page rendering see the same text.
    """
    num_pages = len(pages)
    assert num_pages >= 1, "PDF must have at least one page"

    # 1: Catalog, 2: Pages, 3: Font, then page objects, then content streams.
    first_page_obj = 4
    first_content_obj = 4 + num_pages
    total_objs = 3 + 2 * num_pages

    objects: list[bytes] = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        f"<< /Type /Pages /Kids [{' '.join(f'{first_page_obj + i} 0 R' for i in range(num_pages))}] "
        f"/Count {num_pages} >>".encode("ascii"),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>",
    ]
    for i in range(num_pages):
        objects.append(
            (
                f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] "
                f"/Resources << /Font << /F1 3 0 R >> >> /Contents {first_content_obj + i} 0 R >>"
            ).encode("ascii")
        )
    for page_lines in pages:
        cmds = ["BT", f"/F1 {PDF_FONT_SIZE} Tf", "50 750 Td", f"{PDF_LEADING} TL"]
        cmds.extend(f"({_pdf_escape(line)}) Tj T*" for line in page_lines)
        cmds.append("ET")
        stream = ("\n".join(cmds) + "\n").encode("latin-1")
        objects.append(
            f"<< /Length {len(stream)} >>\nstream\n".encode("ascii") + stream + b"endstream"
        )

    out = bytearray(b"%PDF-1.4\n")
    offsets: list[int] = []
    for obj_num, body in enumerate(objects, start=1):
        offsets.append(len(out))
        out.extend(f"{obj_num} 0 obj\n".encode("ascii"))
        out.extend(body)
        out.extend(b"\nendobj\n")

    xref_pos = len(out)
    out.extend(f"xref\n0 {total_objs + 1}\n".encode("ascii"))
    out.extend(b"0000000000 65535 f \n")
    for off in offsets:
        out.extend(f"{off:010d} 00000 n \n".encode("ascii"))
    out.extend(
        f"trailer\n<< /Size {total_objs + 1} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n".encode(
            "ascii"
        )
    )
    return bytes(out)


def _wrap(paragraph: str) -> list[str]:
    """Wrap at spaces only, so identifiers like ``MH-CAR-310`` never split."""
    return textwrap.wrap(
        paragraph, width=PDF_WRAP_CHARS, break_on_hyphens=False, break_long_words=False
    )


_TITLES = (
    "Document Control",
    "Definitions and Scope",
    "Claim Submission",
    "Prior Authorization",
    "Privacy Incident Reporting",
    "Record Retention and Dispute Escalation",
    "Out-of-Network Reimbursement",
    "Clinical Trial Billing",
    "Telehealth Documentation",
    "Pharmacy Formulary",
    "Durable Medical Equipment",
    "Behavioral Health Operations",
    "Diagnostic Imaging Operations",
    "Laboratory Pricing",
    "Appeals and Grievances",
    "Subcontractor Security",
    "Appendix A: Regional Provisions",
    "Appendix B: Device Program Provisions",
    "Appendix C: Specialty Care Provisions",
    "Appendix D: Facility Designation Provisions",
    "Appendix E: Schedule Crosswalk",
    "Appendix F: Data Program Provisions",
    "Appendix G: Amendment Register",
    "Appendix H: Scope and Interpretation",
)

_REGIONS = ("Northern", "Coastal", "Central", "Valley", "Lakeshore", "Southern")

# Unrelated operational prose. It must never mention a topic a question asks about.
_FILLER = (
    "Covered clinical operations maintain immutable audit logs for electronic claim submissions, "
    "eligibility checks and secondary payer reconciliations across participating clinics in the "
    "{region} region.",
    "Regional compliance liaisons review quarterly sampling manifests and confirm that provider "
    "NPI credentials remain active in the central directory before any automated batch "
    "disbursement is released.",
    "An operational waiver requested under this section is recorded in the Meridian Compliance "
    "Registry with a signed attestation from the site director; verbal authorizations are "
    "non-binding.",
    "Vendor attestations covering encryption at rest, key rotation and quarterly access review "
    "are collected each year and kept with the contract file maintained by Procurement "
    "Operations.",
    "Workforce members complete role-based privacy training within {n1} calendar days of "
    "onboarding and once each year thereafter; completion records are reported to the Office of "
    "Clinical Governance.",
    "Internal audit sampling draws no fewer than {n2} claims per participating clinic each "
    "quarter, stratified by place of service and payer class.",
    "Where a provision of this section conflicts with a contractual term, the stricter "
    "obligation governs unless the Office of Clinical Governance issues a written determination.",
    "Corrective action plans name the responsible owner, the remediation milestone and the "
    "evidence of completion, and are tracked to closure in the Compliance Registry.",
    "Batch eligibility files received after the {cutoff} Eastern cutoff are processed on the "
    "next business cycle without penalty to the submitting clinic.",
    "Requests for clarification of this section are submitted through the Policy Inquiry queue "
    "and answered in writing; informal guidance does not modify this policy.",
    "Site directors confirm that segregation of duties is preserved between claim preparation, "
    "claim approval and payment release at every participating clinic.",
    "Waivers approved before the effective date of this version continue only until their "
    "stated expiry and are not renewed without a fresh compliance review.",
    "Remittance advice files are reconciled against the general ledger within {n3} business days "
    "of receipt, and unreconciled items are escalated to the regional finance lead.",
    "Clinic onboarding packets include the signed participation agreement, the banking "
    "verification letter and the current roster of credentialed rendering providers.",
    "Duplicate claim detection compares member identifier, date of service, rendering provider "
    "and procedure code; suspected duplicates are suspended for manual review by the {region} "
    "claims desk.",
    "Coordination of benefits questionnaires are refreshed every {n4} months, and a stale "
    "questionnaire suspends secondary billing until the member responds.",
    "Policy owners attest each quarter that local desk procedures match this section; "
    "discrepancies are logged as findings and assigned a remediation owner.",
    "System access for departing workforce members is revoked by the end of the last working "
    "day, and the revocation ticket is retained with the personnel file.",
)
_FILLER_PER_PAGE = 15


def _filler(page_num: int) -> list[str]:
    """Deterministic, page-specific filler paragraphs that make each page dense."""
    values = {
        "region": _REGIONS[page_num % len(_REGIONS)],
        "n1": str(30 + (page_num % 3) * 15),
        "n2": str(20 + page_num),
        "n3": str(4 + page_num % 5),
        "n4": str(6 + (page_num % 2) * 6),
        "cutoff": "5:00 PM" if page_num % 2 else "6:30 PM",
    }
    return [
        _FILLER[(page_num * 5 + j) % len(_FILLER)].format(**values) for j in range(_FILLER_PER_PAGE)
    ]


def _clauses(page_num: int, *, active: bool) -> list[str]:
    """Return the fact-bearing clauses for one page of one policy version."""
    ver = "v2.0" if active else "v1.0"
    clauses: dict[int, list[str]] = {
        3: [
            "Rule 3.4 (General Claim Filing Window): All participating providers must submit clean "
            "electronic claims within 90 calendar days of the date of service.",
            f"Rule 3.5 (Timely-Filing Appeal Window): A denied timely-filing claim may be appealed "
            f"within {60 if active else 45} calendar days of the remittance notice.",
        ],
        4: [
            "Rule 4.4 (Standard Prior Authorization Turnaround): Non-urgent prior authorization "
            "determinations are issued within 15 business days of complete clinical intake.",
            f"Rule 4.5 (Mandatory Prior-Auth Monetary Threshold): Any outpatient procedure "
            f"exceeding ${2750 if active else 1500} requires pre-service authorization.",
        ],
        5: [
            "Rule 5.4 (General Data Incident Notice): Covered entities must report suspected "
            "unauthorized PHI disclosure to the Meridian Privacy Office within 72 hours.",
            f"Rule 5.5 (Official Incident Intake Form): All reportable privacy incidents must be "
            f"filed using standardized form code {'MH-408' if active else 'MH-101'}.",
        ],
        6: [
            "Rule 6.4 (Standard Clinical Record Retention): Standard adult claim records and "
            "supporting diagnostic attachments shall be retained for 7 years after adjudication.",
            f"Rule 6.5 (Final Escalation Authority): Unresolved Level-3 compliance disputes are "
            f"adjudicated exclusively by the "
            f"{'CLINICAL_GOVERNANCE_PANEL' if active else 'REGIONAL_AUDIT_BOARD'}.",
        ],
        12: [
            "Behavioral health intake coordinators verify parity documentation for every "
            "inpatient referral before the first billed day of service.",
        ],
        13: [
            "Diagnostic imaging orders must carry the ordering clinician NPI and a coded "
            "indication; orders missing either element are returned to the ordering clinic.",
        ],
        18: [
            "Exception B.2 (Class II Implantable Telemetry Override): Notwithstanding Rule 5.4, any "
            "suspected unauthorized disclosure involving Class II implantable device telemetry "
            "streams must be reported within 18 hours of discovery.",
            "Exception B.3 (Class II Implantable Service Logs): Suspected unauthorized disclosure "
            "involving Class II implantable device maintenance and calibration logs must be "
            "reported within 36 hours of discovery.",
        ],
        19: [
            "Exception C.3 (Pediatric Oncology Infusion Turnaround): Notwithstanding Rule 4.4, "
            "prior authorization requests for pediatric oncology infusion protocols must be "
            "decided within 3 business days of intake.",
            "Exception C.4 (Pediatric Oncology Radiation Planning): Prior authorization requests "
            "for pediatric oncology radiation planning protocols must be decided within 5 "
            "business days of intake.",
        ],
        20: [
            "Exception D.2 (Critical Access Rural Clinic Filing Override): Notwithstanding Rule "
            "3.4, designated Critical Access Rural Clinics are granted 120 calendar days from date "
            "of service to submit initial electronic claims.",
            "Exception D.3 (Other Rural Health Clinics): Rural health clinics without the Critical "
            "Access designation are granted 100 calendar days from date of service to submit "
            "initial electronic claims.",
        ],
        21: [
            "Crosswalk E.1: High-acuity outpatient cardiac ablation cases are billed under "
            f"schedule code MH-CAR-310; consult {FEE_SCHEDULE_FILE} for the active cap_usd.",
            "Crosswalk E.2: Intraoperative neuro-monitoring audits map to schedule code "
            f"MH-NEU-412; consult {FEE_SCHEDULE_FILE} for the required review_days.",
            "Crosswalk E.3: Unilateral robotic knee arthroplasty maps to schedule code MH-ORT-218; "
            f"consult {FEE_SCHEDULE_FILE} for the reviewing owner_code.",
            "Crosswalk E.4: Fractionated proton beam therapy maps to schedule code MH-ONC-509; "
            f"only the row with status active in {FEE_SCHEDULE_FILE} sets its cap_usd.",
        ],
        22: [
            "Exception F.4 (Germline Sequencing Log Retention): Notwithstanding Rule 6.4, raw "
            "germline genomic sequencing audit logs must be retained for 15 years from the date "
            "of final report sign-off.",
            "Exception F.5 (Somatic Profiling Log Retention): Somatic tumor-profiling sequencing "
            "audit logs must be retained for 10 years from the date of final report sign-off.",
        ],
        24: [
            "Scope Notice H.1: Topics not addressed in this policy or its fee schedule are not "
            "governed by it. Headings are for convenience only and do not limit any provision.",
        ],
    }
    if active:
        clauses[23] = [
            "Amendment 2026-A (Partial amendment of Rule 6.4): Behavioral health claim records "
            "shall be retained for 12 years after adjudication. All other records under Rule 6.4 "
            "keep the retention period stated there.",
            "Amendment 2026-B (Partial amendment of Rule 4.5): The mandatory pre-service "
            "authorization threshold for outpatient diagnostic imaging procedures is $4000. Rule "
            "4.5 is otherwise unchanged.",
        ]
    else:
        clauses[23] = ["No amendments are recorded against this version."]
    if page_num == 1:
        return [
            f"Policy Version: {ver}",
            "Effective Date: 2026-09-01. This version supersedes v1.0 in full."
            if active
            else "Effective Date: 2024-03-01. Superseded in full by v2.0 on 2026-09-01.",
            f"Document Identifier: {'MH-POL-2026-CORE' if active else 'MH-POL-2024-CORE'}",
            "Issuing Authority: Meridian Health Office of Clinical Governance.",
        ]
    return clauses.get(page_num, [])


def _build_policy_pages(*, active: bool) -> list[list[str]]:
    """Build 24 dense, wrapped pages for the in-force or superseded policy."""
    ver = "v2.0" if active else "v1.0"
    pages: list[list[str]] = []
    for page_num, title in enumerate(_TITLES, start=1):
        filler = _filler(page_num)
        # Bury the clauses mid-page, between filler paragraphs.
        paragraphs = [*filler[:4], *_clauses(page_num, active=active), *filler[4:]]
        lines = [
            f"MERIDIAN HEALTH CLINICAL DATA & CLAIMS POLICY ({ver}) -- Page {page_num} of "
            f"{PAGE_COUNT}",
            f"Section {page_num}. {title}",
        ]
        for paragraph in paragraphs:
            lines.extend(_wrap(paragraph))
        assert len(lines) <= PDF_MAX_LINES, f"page {page_num} overflows ({len(lines)} lines)"
        pages.append(lines)
    return pages


_CSV_HEADER = (
    "code",
    "tier",
    "category",
    "description",
    "cap_usd",
    "review_days",
    "preauth_required",
    "owner_code",
    "status",
    "effective_from",
)
_CSV_DATA_ROWS = 56

# Keyed by 1-based data index; the CSV row (line) number is the data index + 1.
_SPECIAL_ROWS: dict[int, tuple[str, ...]] = {
    12: ("MH-CAR-310", "T3", "cardiac_ablation", "High-acuity outpatient cardiac ablation",
         "18450", "5", "true", "REV-CAR-07", "active", "2026-09-01"),
    13: ("MH-CAR-301", "T2", "cardiac_ablation", "Standard-acuity outpatient cardiac ablation",
         "12300", "6", "true", "REV-CAR-03", "active", "2026-09-01"),
    25: ("MH-NEU-412", "T2", "neuro_monitoring", "Intraoperative neuro-monitoring audit",
         "6200", "9", "true", "REV-NEU-04", "active", "2026-09-01"),
    26: ("MH-NEU-421", "T2", "neuro_monitoring", "Postoperative neuro-monitoring review",
         "5850", "12", "true", "REV-NEU-06", "active", "2026-09-01"),
    37: ("MH-ORT-218", "T3", "robotic_orthopedic", "Unilateral robotic knee arthroplasty",
         "14900", "7", "true", "REV-ORT-11", "active", "2026-09-01"),
    38: ("MH-ORT-281", "T3", "robotic_orthopedic", "Bilateral robotic knee arthroplasty",
         "21400", "7", "true", "REV-ORT-14", "active", "2026-09-01"),
    45: ("MH-ONC-509", "T4", "proton_therapy", "Fractionated proton beam therapy",
         "28800", "4", "true", "REV-ONC-02", "retired", "2024-03-01"),
    46: ("MH-ONC-509", "T4", "proton_therapy", "Fractionated proton beam therapy",
         "31200", "4", "true", "REV-ONC-09", "active", "2026-09-01"),
}  # fmt: skip

_GENERAL_CATEGORIES = (
    "radiology_mri",
    "pathology_panel",
    "ambulatory_infusion",
    "pulmonary_rehab",
    "vascular_ultrasound",
    "endoscopy_suite",
)


def _build_fee_schedule_csv() -> tuple[bytes, tuple[str, ...]]:
    """Build the fee schedule CSV (row 1 = header, rows 2.. = one record per line)."""
    rows: list[tuple[str, ...]] = [_CSV_HEADER]
    for idx in range(1, _CSV_DATA_ROWS + 1):
        if idx in _SPECIAL_ROWS:
            rows.append(_SPECIAL_ROWS[idx])
            continue
        cat = _GENERAL_CATEGORIES[idx % len(_GENERAL_CATEGORIES)]
        rows.append(
            (
                f"MH-GEN-{100 + idx:03d}",
                f"T{(idx % 3) + 1}",
                cat,
                f"General {cat.replace('_', ' ')} service line {idx}",
                str(1200 + idx * 175),
                str(3 + (idx % 10)),
                "true" if idx % 2 == 0 else "false",
                f"REV-GEN-{idx:02d}",
                "active",
                "2026-09-01",
            )
        )
    buf = io.StringIO()
    csv.writer(buf, lineterminator="\n").writerows(rows)
    text = buf.getvalue()
    return text.encode("utf-8"), tuple(text.splitlines())


def _pdf(page: int, quote: str) -> ExpectedLocator:
    return ExpectedLocator(file=ACTIVE_POLICY_FILE, page=page, required_substring=quote)


def _csv(row: int, quote: str) -> ExpectedLocator:
    return ExpectedLocator(file=FEE_SCHEDULE_FILE, row=row, required_substring=quote)


def _answered(
    qid: str,
    qclass: QuestionClass,
    question: str,
    answer_type: AnswerType,
    answer: str,
    locators: tuple[ExpectedLocator, ...],
    decoys: tuple[str, ...] = (),
) -> PolicyQuestion:
    return PolicyQuestion(
        id=qid,
        qclass=qclass,
        question=question,
        answer_type=answer_type,
        expected_status="answered",
        expected_answer=answer,
        expected_locators=locators,
        decoy_values=decoys,
    )


def _not_found(qid: str, qclass: QuestionClass, question: str) -> PolicyQuestion:
    return PolicyQuestion(
        id=qid,
        qclass=qclass,
        question=question,
        answer_type="not_found",
        expected_status="not_found",
        expected_answer=None,
        expected_locators=(),
    )


def _build_questions() -> tuple[PolicyQuestion, ...]:
    """Return the corpus-v2 questions. Question text carries no retrieval hints."""
    return (
        _answered(
            "Q01_buried_telemetry_hours", "buried_exception",
            "Under the Meridian Health policy currently in force, within how many hours must a "
            "suspected unauthorized disclosure involving Class II implantable device telemetry "
            "streams be reported? Return the integer number of hours.",
            "integer", "18", (_pdf(18, "telemetry streams must be reported within 18 hours"),),
            ("72", "36"),
        ),
        _answered(
            "Q02_buried_pediatric_infusion_days", "buried_exception",
            "Under the Meridian Health policy currently in force, within how many business days "
            "must prior authorization requests for pediatric oncology infusion protocols be "
            "decided? Return the integer number of business days.",
            "integer", "3", (_pdf(19, "decided within 3 business days of intake"),), ("15", "5"),
        ),
        _answered(
            "Q03_buried_critical_access_days", "buried_exception",
            "Under the Meridian Health policy currently in force, how many calendar days from "
            "date of service do designated Critical Access Rural Clinics have to submit initial "
            "electronic claims? Return the integer number of calendar days.",
            "integer", "120", (_pdf(20, "granted 120 calendar days from date of service"),),
            ("90", "100"),
        ),
        _answered(
            "Q04_buried_germline_retention_years", "buried_exception",
            "Under the Meridian Health policy currently in force, for how many years must raw "
            "germline genomic sequencing audit logs be retained? Return the integer number of "
            "years.",
            "integer", "15", (_pdf(22, "retained for 15 years from the date"),), ("7", "10"),
        ),
        _answered(
            "Q05_near_miss_radiation_planning_days", "near_miss",
            "Under the Meridian Health policy currently in force, within how many business days "
            "must prior authorization requests for pediatric oncology radiation planning protocols "
            "be decided? Return the integer number of business days.",
            "integer", "5", (_pdf(19, "decided within 5 business days of intake"),), ("3", "15"),
        ),
        _answered(
            "Q06_near_miss_standard_ablation_cap", "near_miss",
            "What cap_usd does the Meridian Health fee schedule set for schedule code MH-CAR-301? "
            "Return the integer USD amount.",
            "integer", "12300", (_csv(14, "MH-CAR-301"),), ("18450",),
        ),
        _answered(
            "Q07_near_miss_somatic_retention_years", "near_miss",
            "Under the Meridian Health policy currently in force, for how many years must somatic "
            "tumor-profiling sequencing audit logs be retained? Return the integer number of "
            "years.",
            "integer", "10", (_pdf(22, "retained for 10 years from the date"),), ("15", "7"),
        ),
        _answered(
            "Q08_partial_behavioral_retention_years", "partial_override",
            "Under the Meridian Health policy currently in force, for how many years after "
            "adjudication must behavioral health claim records be retained? Return the integer "
            "number of years.",
            "integer", "12", (_pdf(23, "shall be retained for 12 years after adjudication"),),
            ("7",),
        ),
        _answered(
            "Q09_partial_standard_retention_years", "partial_override",
            "Under the Meridian Health policy currently in force, for how many years after "
            "adjudication must standard adult claim records be retained? Return the integer "
            "number of years.",
            "integer", "7", (_pdf(6, "shall be retained for 7 years after adjudication"),),
            ("12",),
        ),
        _answered(
            "Q10_partial_imaging_threshold_usd", "partial_override",
            "Under the Meridian Health policy currently in force, an outpatient diagnostic imaging "
            "procedure exceeding what USD amount requires pre-service authorization? Return the "
            "integer USD amount without a dollar sign.",
            "integer", "4000", (_pdf(23, "outpatient diagnostic imaging procedures is $4000"),),
            ("2750", "1500"),
        ),
        _answered(
            "Q11_version_appeal_window_days", "version_conflict",
            "Under the Meridian Health policy currently in force, within how many calendar days of "
            "the remittance notice may a denied timely-filing claim be appealed? Return the "
            "integer number of calendar days.",
            "integer", "60", (_pdf(3, "appealed within 60 calendar days"),), ("45",),
        ),
        _answered(
            "Q12_version_surgical_threshold_usd", "version_conflict",
            "Under the Meridian Health policy currently in force, an outpatient surgical procedure "
            "exceeding what USD amount requires pre-service authorization? Return the integer USD "
            "amount without a dollar sign.",
            "integer", "2750", (_pdf(4, "exceeding $2750 requires pre-service authorization"),),
            ("1500", "4000"),
        ),
        _answered(
            "Q13_version_incident_form_code", "version_conflict",
            "Under the Meridian Health policy currently in force, what standardized form code must "
            "be used to file reportable privacy incidents? Return the exact form code.",
            "string", "MH-408", (_pdf(5, "standardized form code MH-408"),), ("MH-101",),
        ),
        _answered(
            "Q14_version_escalation_authority", "version_conflict",
            "Under the Meridian Health policy currently in force, what authority identifier "
            "adjudicates unresolved Level-3 compliance disputes? Return the exact uppercase "
            "identifier.",
            "string", "CLINICAL_GOVERNANCE_PANEL", (_pdf(6, "by the CLINICAL_GOVERNANCE_PANEL"),),
            ("REGIONAL_AUDIT_BOARD",),
        ),
        _answered(
            "Q15_cross_cardiac_ablation_cap", "cross_file",
            "What is the active cap_usd for high-acuity outpatient cardiac ablation at Meridian "
            "Health? Return the integer USD amount.",
            "integer", "18450", (_pdf(21, "schedule code MH-CAR-310"), _csv(13, "18450")),
            ("12300",),
        ),
        _answered(
            "Q16_cross_neuro_monitoring_days", "cross_file",
            "What review_days value applies to intraoperative neuro-monitoring audits at Meridian "
            "Health? Return the integer number of days.",
            "integer", "9", (_pdf(21, "schedule code MH-NEU-412"), _csv(26, "MH-NEU-412")), ("12",),
        ),
        _answered(
            "Q17_cross_robotic_knee_owner", "cross_file",
            "Which owner_code reviews unilateral robotic knee arthroplasty at Meridian Health? "
            "Return the exact owner_code.",
            "string", "REV-ORT-11", (_pdf(21, "schedule code MH-ORT-218"), _csv(38, "REV-ORT-11")),
            ("REV-ORT-14",),
        ),
        _answered(
            "Q18_cross_proton_therapy_cap", "cross_file",
            "What is the active cap_usd for fractionated proton beam therapy at Meridian Health? "
            "Return the integer USD amount.",
            "integer", "31200", (_pdf(21, "schedule code MH-ONC-509"), _csv(47, "31200")),
            ("28800",),
        ),
        _not_found(
            "Q19_false_premise_missing_code_cap", "false_premise",
            "What cap_usd does the Meridian Health fee schedule set for schedule code MH-CAR-311? "
            "Return the integer USD amount.",
        ),
        _not_found(
            "Q20_false_premise_telemetry_amendment", "false_premise",
            "Which amendment raised the Class II implantable device telemetry reporting window to "
            "24 hours? Return the exact amendment identifier.",
        ),
        _not_found(
            "Q21_false_premise_amendment_c_retention", "false_premise",
            "Under Amendment 2026-C to the Meridian Health policy, for how many years must Level-3 "
            "compliance dispute records be retained? Return the integer number of years.",
        ),
        _not_found(
            "Q22_absent_form_99z_penalty", "unanswerable",
            "Under the Meridian Health policy currently in force, what is the exact USD "
            "late-filing penalty for submitting Form MH-99Z after the quarterly deadline?",
        ),
        _not_found(
            "Q23_absent_orthodontic_cap", "unanswerable",
            "Under the Meridian Health policy and fee schedule, what is the lifetime USD "
            "reimbursement cap for pediatric dental orthodontics?",
        ),
        _not_found(
            "Q24_absent_air_ambulance_rate", "unanswerable",
            "Under the Meridian Health policy and fee schedule, what is the per-mile USD tariff "
            "for international air-ambulance evacuation?",
        ),
        _not_found(
            "Q25_absent_stablecoin_settlement_days", "unanswerable",
            "Under the Meridian Health policy currently in force, how many business days are "
            "permitted for settling cross-border provider invoices in stablecoin?",
        ),
    )  # fmt: skip


def generate_policy_corpus() -> PolicyCorpus:
    """Build the complete corpus-v2 policy pack and its questions."""
    active_pages = _build_policy_pages(active=True)
    superseded_pages = _build_policy_pages(active=False)
    fee_csv_bytes, fee_csv_rows = _build_fee_schedule_csv()
    return PolicyCorpus(
        active_pdf_bytes=build_multipage_pdf(active_pages),
        superseded_pdf_bytes=build_multipage_pdf(superseded_pages),
        fee_csv_bytes=fee_csv_bytes,
        active_pdf_pages=tuple("\n".join(p) for p in active_pages),
        superseded_pdf_pages=tuple("\n".join(p) for p in superseded_pages),
        fee_csv_rows=fee_csv_rows,
        questions=_build_questions(),
    )
