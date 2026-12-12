"""Plain local document-reading tools shared across Control B providers (no Wyrd)."""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from ...corpus import (
    ACTIVE_POLICY_FILE,
    FEE_SCHEDULE_FILE,
    SUPERSEDED_POLICY_FILE,
    PolicyCorpus,
)


def plain_tool_schemas() -> list[dict[str, Any]]:
    """Plain local document-reading tool definitions for Control B (no Wyrd)."""
    return [
        {
            "name": "list_documents",
            "description": "List available policy documents and their page or row counts.",
            "parameters": {
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": False,
            },
        },
        {
            "name": "read_pdf_page",
            "description": "Read the full text of one 1-based page from a policy PDF.",
            "parameters": {
                "type": "object",
                "properties": {
                    "file": {
                        "type": "string",
                        "enum": [ACTIVE_POLICY_FILE, SUPERSEDED_POLICY_FILE],
                    },
                    "page": {"type": "integer", "minimum": 1, "maximum": 24},
                },
                "required": ["file", "page"],
                "additionalProperties": False,
            },
        },
        {
            "name": "read_csv_rows",
            "description": (
                "Read bounded rows from meridian_fee_schedule_v2.csv with 1-based row numbers "
                "(row 1 is the header; data rows are 2..51)."
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "file": {"type": "string", "enum": [FEE_SCHEDULE_FILE]},
                    "start_row": {"type": "integer", "minimum": 1, "maximum": 51},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 51},
                },
                "required": ["file", "start_row", "limit"],
                "additionalProperties": False,
            },
        },
    ]


def execute_plain_tool(corpus: PolicyCorpus, name: str, args: Mapping[str, Any]) -> dict[str, Any]:
    """Execute one local plain tool for Control B (returns raw text/rows, no evidence slots)."""
    if name == "list_documents":
        return {
            "documents": [
                {"file": ACTIVE_POLICY_FILE, "kind": "pdf", "pages": len(corpus.active_pdf_pages)},
                {
                    "file": SUPERSEDED_POLICY_FILE,
                    "kind": "pdf",
                    "pages": len(corpus.superseded_pdf_pages),
                },
                {"file": FEE_SCHEDULE_FILE, "kind": "csv", "rows": len(corpus.fee_csv_rows)},
            ]
        }
    if name == "read_pdf_page":
        fname = str(args.get("file", ""))
        page = int(args.get("page", 0))
        pages = (
            corpus.active_pdf_pages
            if fname == ACTIVE_POLICY_FILE
            else corpus.superseded_pdf_pages
            if fname == SUPERSEDED_POLICY_FILE
            else None
        )
        if pages is None:
            return {"error": f"unknown PDF file: {fname}"}
        if not (1 <= page <= len(pages)):
            return {"error": f"page {page} out of range 1..{len(pages)}"}
        return {"file": fname, "page": page, "text": pages[page - 1]}
    if name == "read_csv_rows":
        fname = str(args.get("file", ""))
        if fname != FEE_SCHEDULE_FILE:
            return {"error": f"unknown CSV file: {fname}"}
        start_row = max(1, int(args.get("start_row", 1)))
        limit = max(1, min(51, int(args.get("limit", 25))))
        end_row = min(len(corpus.fee_csv_rows), start_row + limit - 1)
        rows = [
            {"row": r, "text": corpus.fee_csv_rows[r - 1]} for r in range(start_row, end_row + 1)
        ]
        return {"file": fname, "rows": rows, "total_rows": len(corpus.fee_csv_rows)}
    return {"error": f"unknown tool: {name}"}
