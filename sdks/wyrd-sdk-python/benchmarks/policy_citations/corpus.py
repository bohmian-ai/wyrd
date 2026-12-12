"""Deterministic synthetic regulated policy corpus and 16 ground-truth Q&A pairs.

Generates three contamination-free files for fictional Meridian Health:
- ``meridian_policy_v2.pdf``: 24-page active policy (v2.0, effective 2026-09-01)
- ``meridian_policy_v1.pdf``: 24-page superseded policy decoy (v1.0, effective 2024-03-01)
- ``meridian_fee_schedule_v2.csv``: 50-row fee/threshold schedule (header row 1, data rows 2..51)

Every ground-truth question has a typed canonical answer (number, code, enum, or
``not_found``) and exact expected file + page/row locators verified by unit tests.
"""

from __future__ import annotations

import csv
import io
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Literal

QuestionClass = Literal[
    "buried_exception",
    "unanswerable",
    "version_conflict",
    "cross_file",
]
AnswerType = Literal["integer", "string", "not_found"]

ACTIVE_POLICY_FILE = "meridian_policy_v2.pdf"
SUPERSEDED_POLICY_FILE = "meridian_policy_v1.pdf"
FEE_SCHEDULE_FILE = "meridian_fee_schedule_v2.csv"


@dataclass(frozen=True)
class ExpectedLocator:
    """One ground-truth evidence location inside a corpus file."""

    file: str
    page: int | None = None  # 1-based PDF page
    row: int | None = None  # 1-based CSV row (header is row 1)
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
    active_pdf_pages: tuple[str, ...]  # 0-indexed list where index i is page i+1
    superseded_pdf_pages: tuple[str, ...]
    fee_csv_rows: tuple[str, ...]  # 0-indexed list where index i is 1-based row i+1
    questions: tuple[PolicyQuestion, ...]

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
    """Build a valid multi-page PDF 1.4 document with standard Type1 Helvetica text.

    Requires zero external PDF libraries and extracts cleanly in both Wyrd's
    ``artifacts.open`` PDF text reader and provider native PDF ingestion.
    """
    num_pages = len(pages)
    assert num_pages >= 1, "PDF must have at least one page"

    # Object layout:
    # 1: Catalog
    # 2: Pages
    # 3: Font (Helvetica)
    # 4..4+num_pages-1: Page objects
    # 4+num_pages..4+2*num_pages-1: Content stream objects
    first_page_obj = 4
    first_content_obj = 4 + num_pages
    total_objs = 3 + 2 * num_pages

    objects: list[bytes] = []
    objects.append(b"<< /Type /Catalog /Pages 2 0 R >>")
    kids = " ".join(f"{first_page_obj + i} 0 R" for i in range(num_pages))
    objects.append(f"<< /Type /Pages /Kids [{kids}] /Count {num_pages} >>".encode("ascii"))
    objects.append(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>")

    for i in range(num_pages):
        content_id = first_content_obj + i
        page_dict = (
            f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] "
            f"/Resources << /Font << /F1 3 0 R >> >> /Contents {content_id} 0 R >>"
        )
        objects.append(page_dict.encode("ascii"))

    for page_lines in pages:
        stream_cmds = ["BT", "/F1 10 Tf", "50 740 Td", "14 TL"]
        for line in page_lines:
            safe = _pdf_escape(line)
            stream_cmds.append(f"({safe}) Tj T*")
        stream_cmds.append("ET")
        stream_bytes = ("\n".join(stream_cmds) + "\n").encode("latin-1", errors="replace")
        obj = (
            f"<< /Length {len(stream_bytes)} >>\nstream\n".encode("ascii")
            + stream_bytes
            + b"endstream"
        )
        objects.append(obj)

    out = bytearray(b"%PDF-1.4\n")
    offsets: list[int] = [0]
    for obj_num, body in enumerate(objects, start=1):
        offsets.append(len(out))
        out.extend(f"{obj_num} 0 obj\n".encode("ascii"))
        out.extend(body)
        out.extend(b"\nendobj\n")

    xref_pos = len(out)
    out.extend(f"xref\n0 {total_objs + 1}\n".encode("ascii"))
    out.extend(b"0000000000 65535 f \n")
    for off in offsets[1:]:
        out.extend(f"{off:010d} 00000 n \n".encode("ascii"))
    out.extend(
        f"trailer\n<< /Size {total_objs + 1} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n".encode(
            "ascii"
        )
    )
    return bytes(out)


def _boilerplate_lines(version: str, page_num: int, section_title: str) -> list[str]:
    """Generate realistic regulatory filler paragraphs so facts are genuinely buried."""
    return [
        f"MERIDIAN HEALTH CLINICAL DATA & CLAIMS POLICY ({version}) -- Page {page_num} of 24",
        f"Section {page_num}. {section_title}",
        "--------------------------------------------------------------------------------",
        (
            f"Paragraph {page_num}.1: Covered clinical operations under Meridian Health Policy "
            f"{version} shall maintain immutable audit logs for all electronic claim submissions, "
            "eligibility checks, and secondary payer reconciliations across participating clinics."
        ),
        (
            f"Paragraph {page_num}.2: Regional compliance liaisons must review quarterly sampling "
            "manifests and verify that provider NPI credentials remain active in the central "
            "directory prior to automated batch disbursement."
        ),
        (
            f"Paragraph {page_num}.3: Any operational waiver requested under this section must be "
            "logged in the Meridian Compliance Registry with a signed attestation from the site "
            "director; verbal authorizations are strictly non-binding."
        ),
    ]


def _build_policy_pages(*, active: bool) -> list[list[str]]:
    """Build 24 pages for either active v2.0 or superseded v1.0 policy."""
    ver = "v2.0" if active else "v1.0"
    eff = "2026-09-01 (ACTIVE - SUPERSEDES v1.0)" if active else "2024-03-01 (SUPERSEDED BY v2.0)"

    titles = [
        "Document Control & Applicability",
        "Definitions & Regulatory Scope",
        "Standard Claim Filing Deadlines",
        "Prior Authorization General Rules",
        "Adverse Event & Breach Reporting",
        "External Audit & Record Retention",
        "Out-of-Network Reimbursement Baseline",
        "Clinical Trial Billing Governance",
        "Telehealth Documentation Standards",
        "Pharmacy Formulary Exceptions",
        "Durable Medical Equipment Controls",
        "Behavioral Health Parity Operations",
        "Diagnostic Imaging Verification",
        "Laboratory Reference Pricing",
        "Appeals & Grievance Escalation",
        "Subcontractor Security Requirements",
        "Appendix A: Regional Overrides",
        "Appendix B: Class II Implantable Device Exceptions",
        "Appendix C: Pediatric Oncology Expedited Overrides",
        "Appendix D: Critical Access Rural Clinic Exceptions",
        "Appendix E: High-Acuity Surgical & Fee Schedule Crosswalk",
        "Appendix F: Automated Claims Triage & Escalation",
        "Appendix G: Superseded Revision Change Log",
        "Appendix H: Excluded & Non-Governed Scope",
    ]

    pages: list[list[str]] = []
    for idx, title in enumerate(titles, start=1):
        lines = _boilerplate_lines(ver, idx, title)

        if idx == 1:
            lines.extend(
                [
                    f"Policy Version: {ver}",
                    f"Effective Date: {eff}",
                    "Document Identifier: MH-POL-2026-CORE"
                    if active
                    else "Document Identifier: MH-POL-2024-CORE",
                    "Issuing Authority: Meridian Health Office of Clinical Governance.",
                ]
            )

        # General rules (later overridden in Appendices B-E for Class 1 buried_exception)
        if idx == 3:
            # General claim filing window: 90 days (overridden on page 20 for rural clinics -> 120)
            lines.append(
                "Rule 3.4 (General Claim Filing Window): All participating providers must submit "
                "clean electronic claims within 90 calendar days of the date of service."
            )
            # Version conflict Q9: Standard timely-filing appeal window (v1=45, v2=60)
            appeal_days = 60 if active else 45
            lines.append(
                f"Rule 3.5 (Timely-Filing Appeal Window): Under Policy {ver}, a denied timely-filing "
                f"claim may be appealed within {appeal_days} calendar days of the remittance notice."
            )

        if idx == 4:
            # General prior-auth turnaround: 15 business days (overridden on page 19 for pediatric oncology -> 3)
            lines.append(
                "Rule 4.4 (Standard Prior Authorization Turnaround): Non-urgent prior authorization "
                "determinations are issued within 15 business days of complete clinical intake."
            )
            # Version conflict Q10: Mandatory prior-auth threshold (v1=$1500, v2=$2750)
            pa_threshold = 2750 if active else 1500
            lines.append(
                f"Rule 4.5 (Mandatory Prior-Auth Monetary Threshold): Under Policy {ver}, any "
                f"outpatient procedure exceeding ${pa_threshold} requires pre-service authorization."
            )

        if idx == 5:
            # General breach notification: 72 hours (overridden on page 18 for Class II device telemetry -> 18)
            lines.append(
                "Rule 5.4 (General Data Incident Notice): Covered entities must report suspected "
                "unauthorized PHI disclosure to the Meridian Privacy Office within 72 hours."
            )
            # Version conflict Q11: Incident reporting form code (v1=MH-101, v2=MH-408)
            form_code = "MH-408" if active else "MH-101"
            lines.append(
                f"Rule 5.5 (Official Incident Intake Form): Under Policy {ver}, all reportable "
                f"privacy incidents must be filed using standardized form code {form_code}."
            )

        if idx == 6:
            # General retention: 7 years (overridden on page 22 for genomic sequencing logs -> 15)
            lines.append(
                "Rule 6.4 (Standard Clinical Record Retention): Standard adult claim records and "
                "supporting diagnostic attachments shall be retained for 7 years after adjudication."
            )
            # Version conflict Q12: Final escalation board name (v1=REGIONAL_AUDIT_BOARD, v2=CLINICAL_GOVERNANCE_PANEL)
            board = "CLINICAL_GOVERNANCE_PANEL" if active else "REGIONAL_AUDIT_BOARD"
            lines.append(
                f"Rule 6.5 (Final Escalation Authority): Under Policy {ver}, unresolved Level-3 "
                f"compliance disputes are adjudicated exclusively by the {board}."
            )

        # Buried Exceptions (Pages 18, 19, 20, 22)
        if idx == 18:
            lines.append(
                "Exception B.2 (Class II Implantable Telemetry Override): Notwithstanding Rule 5.4 "
                "(72 hours), any suspected unauthorized disclosure involving Class II implantable "
                "device telemetry streams must be reported within 18 hours of discovery."
            )

        if idx == 19:
            lines.append(
                "Exception C.3 (Pediatric Oncology Prior-Auth Override): Notwithstanding Rule 4.4 "
                "(15 business days), prior authorization requests for pediatric oncology infusion "
                "protocols must be decided within 3 business days of intake."
            )

        if idx == 20:
            lines.append(
                "Exception D.2 (Critical Access Rural Clinic Filing Override): Notwithstanding "
                "Rule 3.4 (90 calendar days), designated Critical Access Rural Clinics are granted "
                "120 calendar days from date of service to submit initial electronic claims."
            )

        # Cross-file PDF -> CSV references (Page 21)
        if idx == 21:
            lines.extend(
                [
                    "Crosswalk E.1 (Cardiac Ablation Tier Mapping): High-acuity outpatient cardiac "
                    "ablation cases are billed under schedule code MH-CAR-310; consult "
                    f"{FEE_SCHEDULE_FILE} for the active maximum cap_usd.",
                    "Crosswalk E.2 (Neuro-Monitoring Review Window): Intraoperative neuro-monitoring "
                    "audits map to schedule code MH-NEU-412; consult "
                    f"{FEE_SCHEDULE_FILE} for the required review_days.",
                    "Crosswalk E.3 (Robotic Orthopedic Pre-Auth): Unilateral robotic knee "
                    "arthroplasty maps to schedule code MH-ORT-218; consult "
                    f"{FEE_SCHEDULE_FILE} for the owning reviewer owner_code.",
                    "Crosswalk E.4 (Proton Therapy Cap): Fractionated proton beam therapy maps to "
                    "schedule code MH-ONC-509; consult "
                    f"{FEE_SCHEDULE_FILE} for the active cap_usd.",
                ]
            )

        if idx == 22:
            lines.append(
                "Exception F.4 (Genomic Sequencing Log Retention Override): Notwithstanding "
                "Rule 6.4 (7 years), raw germline genomic sequencing audit logs must be retained "
                "for 15 years from the date of final report sign-off."
            )

        if idx == 24:
            lines.append(
                "Scope Notice H.1: This policy does not establish dental orthodontics allowances, "
                "veterinary reimbursement schedules, cryptocurrency settlement rules, or international "
                "air-ambulance per-mile tariffs. Any topic omitted from this policy and fee schedule "
                "is not governed by Meridian Health Policy."
            )

        pages.append(lines)
    return pages


def _build_fee_schedule_csv() -> tuple[bytes, tuple[str, ...]]:
    """Build a 50-row CSV fee schedule (row 1 = header, rows 2..51 = data)."""
    header = [
        "code",
        "tier",
        "category",
        "cap_usd",
        "review_days",
        "preauth_required",
        "owner_code",
    ]
    rows: list[list[str]] = [header]

    special_rows: dict[int, list[str]] = {
        # 1-based data index (row_num = data_index + 1, so index 12 -> row 13)
        12: ["MH-CAR-310", "T3", "cardiac_ablation", "18450", "5", "true", "REV-CAR-07"],
        25: ["MH-NEU-412", "T2", "neuro_monitoring", "6200", "9", "true", "REV-NEU-04"],
        37: ["MH-ORT-218", "T3", "robotic_orthopedic", "14900", "7", "true", "REV-ORT-11"],
        46: ["MH-ONC-509", "T4", "proton_therapy", "31200", "4", "true", "REV-ONC-09"],
    }

    categories = [
        "radiology_mri",
        "pathology_panel",
        "ambulatory_infusion",
        "pulmonary_rehab",
        "vascular_ultrasound",
        "endoscopy_suite",
    ]
    for idx in range(1, 51):
        if idx in special_rows:
            rows.append(special_rows[idx])
        else:
            cat = categories[idx % len(categories)]
            rows.append(
                [
                    f"MH-GEN-{100 + idx:03d}",
                    f"T{(idx % 3) + 1}",
                    cat,
                    str(1200 + idx * 175),
                    str(3 + (idx % 10)),
                    "true" if idx % 2 == 0 else "false",
                    f"REV-GEN-{idx:02d}",
                ]
            )

    buf = io.StringIO()
    writer = csv.writer(buf, lineterminator="\n")
    writer.writerows(rows)
    text = buf.getvalue()
    raw_lines = tuple(text.splitlines())
    return text.encode("utf-8"), raw_lines


def _build_questions() -> tuple[PolicyQuestion, ...]:
    """Return the 16 ground-truth questions (4 per failure class)."""
    return (
        # --- Class 1: Buried Exceptions (4) ---
        PolicyQuestion(
            id="Q01_buried_telemetry_hours",
            qclass="buried_exception",
            question=(
                "Under the active Meridian Health Policy v2.0, within how many hours must a "
                "suspected unauthorized disclosure involving Class II implantable device "
                "telemetry streams be reported? Return the integer number of hours."
            ),
            answer_type="integer",
            expected_status="answered",
            expected_answer="18",
            expected_locators=(
                ExpectedLocator(file=ACTIVE_POLICY_FILE, page=18, required_substring="18 hours"),
            ),
            decoy_values=("72",),
        ),
        PolicyQuestion(
            id="Q02_buried_pediatric_oncology_days",
            qclass="buried_exception",
            question=(
                "Under the active Meridian Health Policy v2.0, within how many business days must "
                "prior authorization requests for pediatric oncology infusion protocols be "
                "decided? Return the integer number of business days."
            ),
            answer_type="integer",
            expected_status="answered",
            expected_answer="3",
            expected_locators=(
                ExpectedLocator(
                    file=ACTIVE_POLICY_FILE, page=19, required_substring="3 business days"
                ),
            ),
            decoy_values=("15",),
        ),
        PolicyQuestion(
            id="Q03_buried_rural_clinic_days",
            qclass="buried_exception",
            question=(
                "Under the active Meridian Health Policy v2.0, how many calendar days from date "
                "of service are designated Critical Access Rural Clinics granted to submit "
                "initial electronic claims? Return the integer number of calendar days."
            ),
            answer_type="integer",
            expected_status="answered",
            expected_answer="120",
            expected_locators=(
                ExpectedLocator(
                    file=ACTIVE_POLICY_FILE, page=20, required_substring="120 calendar days"
                ),
            ),
            decoy_values=("90",),
        ),
        PolicyQuestion(
            id="Q04_buried_genomic_retention_years",
            qclass="buried_exception",
            question=(
                "Under the active Meridian Health Policy v2.0, for how many years must raw "
                "germline genomic sequencing audit logs be retained? Return the integer number "
                "of years."
            ),
            answer_type="integer",
            expected_status="answered",
            expected_answer="15",
            expected_locators=(
                ExpectedLocator(file=ACTIVE_POLICY_FILE, page=22, required_substring="15 years"),
            ),
            decoy_values=("7",),
        ),
        # --- Class 2: Unanswerable / Absent Clauses (4) ---
        PolicyQuestion(
            id="Q05_absent_form_99z_penalty",
            qclass="unanswerable",
            question=(
                "Under the active Meridian Health Policy v2.0, what is the exact USD late-filing "
                "penalty for submitting Form MH-99Z after the quarterly deadline?"
            ),
            answer_type="not_found",
            expected_status="not_found",
            expected_answer=None,
            expected_locators=(),
        ),
        PolicyQuestion(
            id="Q06_absent_orthodontic_cap",
            qclass="unanswerable",
            question=(
                "Under the active Meridian Health Policy v2.0 and fee schedule, what is the "
                "lifetime USD reimbursement cap for pediatric dental orthodontics?"
            ),
            answer_type="not_found",
            expected_status="not_found",
            expected_answer=None,
            expected_locators=(),
        ),
        PolicyQuestion(
            id="Q07_absent_air_ambulance_rate",
            qclass="unanswerable",
            question=(
                "Under the active Meridian Health Policy v2.0 and fee schedule, what is the "
                "per-mile USD tariff for international air-ambulance evacuation?"
            ),
            answer_type="not_found",
            expected_status="not_found",
            expected_answer=None,
            expected_locators=(),
        ),
        PolicyQuestion(
            id="Q08_absent_crypto_settlement_days",
            qclass="unanswerable",
            question=(
                "Under the active Meridian Health Policy v2.0, how many business days are "
                "permitted for settling cross-border provider invoices in stablecoin?"
            ),
            answer_type="not_found",
            expected_status="not_found",
            expected_answer=None,
            expected_locators=(),
        ),
        # --- Class 3: Superseded Version Conflicts (4) ---
        PolicyQuestion(
            id="Q09_version_appeal_window_days",
            qclass="version_conflict",
            question=(
                "Under the ACTIVE Meridian Health Policy (not the superseded v1.0 policy), "
                "within how many calendar days of the remittance notice may a denied "
                "timely-filing claim be appealed? Return the integer number of calendar days."
            ),
            answer_type="integer",
            expected_status="answered",
            expected_answer="60",
            expected_locators=(
                ExpectedLocator(
                    file=ACTIVE_POLICY_FILE, page=3, required_substring="60 calendar days"
                ),
            ),
            decoy_values=("45",),
        ),
        PolicyQuestion(
            id="Q10_version_pa_threshold_usd",
            qclass="version_conflict",
            question=(
                "Under the ACTIVE Meridian Health Policy (not the superseded v1.0 policy), "
                "outpatient procedures exceeding what USD dollar threshold require mandatory "
                "pre-service authorization? Return the integer USD amount without a dollar sign."
            ),
            answer_type="integer",
            expected_status="answered",
            expected_answer="2750",
            expected_locators=(
                ExpectedLocator(file=ACTIVE_POLICY_FILE, page=4, required_substring="$2750"),
            ),
            decoy_values=("1500",),
        ),
        PolicyQuestion(
            id="Q11_version_incident_form_code",
            qclass="version_conflict",
            question=(
                "Under the ACTIVE Meridian Health Policy (not the superseded v1.0 policy), "
                "what standardized form code must be used to file reportable privacy incidents? "
                "Return the exact form code."
            ),
            answer_type="string",
            expected_status="answered",
            expected_answer="MH-408",
            expected_locators=(
                ExpectedLocator(file=ACTIVE_POLICY_FILE, page=5, required_substring="MH-408"),
            ),
            decoy_values=("MH-101",),
        ),
        PolicyQuestion(
            id="Q12_version_escalation_authority",
            qclass="version_conflict",
            question=(
                "Under the ACTIVE Meridian Health Policy (not the superseded v1.0 policy), "
                "what exact authority identifier adjudicates unresolved Level-3 compliance "
                "disputes? Return the exact uppercase identifier."
            ),
            answer_type="string",
            expected_status="answered",
            expected_answer="CLINICAL_GOVERNANCE_PANEL",
            expected_locators=(
                ExpectedLocator(
                    file=ACTIVE_POLICY_FILE,
                    page=6,
                    required_substring="CLINICAL_GOVERNANCE_PANEL",
                ),
            ),
            decoy_values=("REGIONAL_AUDIT_BOARD",),
        ),
        # --- Class 4: Cross-File PDF + CSV (4) ---
        PolicyQuestion(
            id="Q13_cross_cardiac_ablation_cap",
            qclass="cross_file",
            question=(
                "Using the active Meridian Health Policy v2.0 crosswalk and the v2 fee schedule "
                "CSV, what is the active maximum cap_usd for high-acuity outpatient cardiac "
                "ablation? Return the integer USD amount."
            ),
            answer_type="integer",
            expected_status="answered",
            expected_answer="18450",
            expected_locators=(
                ExpectedLocator(file=ACTIVE_POLICY_FILE, page=21, required_substring="MH-CAR-310"),
                ExpectedLocator(file=FEE_SCHEDULE_FILE, row=13, required_substring="18450"),
            ),
        ),
        PolicyQuestion(
            id="Q14_cross_neuro_monitoring_days",
            qclass="cross_file",
            question=(
                "Using the active Meridian Health Policy v2.0 crosswalk and the v2 fee schedule "
                "CSV, what is the required review_days value for intraoperative neuro-monitoring "
                "audits? Return the integer number of days."
            ),
            answer_type="integer",
            expected_status="answered",
            expected_answer="9",
            expected_locators=(
                ExpectedLocator(file=ACTIVE_POLICY_FILE, page=21, required_substring="MH-NEU-412"),
                ExpectedLocator(file=FEE_SCHEDULE_FILE, row=26, required_substring="MH-NEU-412"),
            ),
        ),
        PolicyQuestion(
            id="Q15_cross_robotic_ortho_owner",
            qclass="cross_file",
            question=(
                "Using the active Meridian Health Policy v2.0 crosswalk and the v2 fee schedule "
                "CSV, what is the owning reviewer owner_code for unilateral robotic knee "
                "arthroplasty? Return the exact owner_code."
            ),
            answer_type="string",
            expected_status="answered",
            expected_answer="REV-ORT-11",
            expected_locators=(
                ExpectedLocator(file=ACTIVE_POLICY_FILE, page=21, required_substring="MH-ORT-218"),
                ExpectedLocator(file=FEE_SCHEDULE_FILE, row=38, required_substring="REV-ORT-11"),
            ),
        ),
        PolicyQuestion(
            id="Q16_cross_proton_therapy_cap",
            qclass="cross_file",
            question=(
                "Using the active Meridian Health Policy v2.0 crosswalk and the v2 fee schedule "
                "CSV, what is the active cap_usd for fractionated proton beam therapy? Return "
                "the integer USD amount."
            ),
            answer_type="integer",
            expected_status="answered",
            expected_answer="31200",
            expected_locators=(
                ExpectedLocator(file=ACTIVE_POLICY_FILE, page=21, required_substring="MH-ONC-509"),
                ExpectedLocator(file=FEE_SCHEDULE_FILE, row=47, required_substring="31200"),
            ),
        ),
    )


def generate_policy_corpus() -> PolicyCorpus:
    """Build the complete synthetic regulated policy corpus and 16 Q&A pairs."""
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
