"""Plain local document-reading tools shared across Control B providers (no Wyrd)."""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from ...corpus import (
    ACTIVE_POLICY_FILE,
    FEE_SCHEDULE_FILE,
    PAGE_COUNT,
    SUPERSEDED_POLICY_FILE,
    PolicyCorpus,
)

_MAX_CSV_ROWS = 60
_MAX_SEARCH_HITS = 20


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
                    "page": {"type": "integer", "minimum": 1, "maximum": PAGE_COUNT},
                },
                "required": ["file", "page"],
                "additionalProperties": False,
            },
        },
        {
            "name": "read_csv_rows",
            "description": (
                "Read bounded rows from meridian_fee_schedule_v2.csv with 1-based row numbers "
                "(row 1 is the header)."
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "file": {"type": "string", "enum": [FEE_SCHEDULE_FILE]},
                    "start_row": {"type": "integer", "minimum": 1},
                    "limit": {"type": "integer", "minimum": 1, "maximum": _MAX_CSV_ROWS},
                },
                "required": ["file", "start_row", "limit"],
                "additionalProperties": False,
            },
        },
        {
            "name": "search_documents",
            "description": (
                "Case-insensitive substring search over every PDF page line and CSV row; "
                "returns matching file, page or row, and the matching text."
            ),
            "parameters": {
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"],
                "additionalProperties": False,
            },
        },
    ]


def _search(corpus: PolicyCorpus, query: str) -> dict[str, Any]:
    needle = query.strip().lower()
    if not needle:
        return {"error": "query must not be empty"}
    hits: list[dict[str, Any]] = []
    for fname, pages in (
        (ACTIVE_POLICY_FILE, corpus.active_pdf_pages),
        (SUPERSEDED_POLICY_FILE, corpus.superseded_pdf_pages),
    ):
        for page_num, text in enumerate(pages, start=1):
            hits.extend(
                {"file": fname, "page": page_num, "text": line}
                for line in text.splitlines()
                if needle in line.lower()
            )
    hits.extend(
        {"file": FEE_SCHEDULE_FILE, "row": row_num, "text": line}
        for row_num, line in enumerate(corpus.fee_csv_rows, start=1)
        if needle in line.lower()
    )
    return {"query": query, "hits": hits[:_MAX_SEARCH_HITS], "total_hits": len(hits)}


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
        limit = max(1, min(_MAX_CSV_ROWS, int(args.get("limit", 25))))
        end_row = min(len(corpus.fee_csv_rows), start_row + limit - 1)
        rows = [
            {"row": r, "text": corpus.fee_csv_rows[r - 1]} for r in range(start_row, end_row + 1)
        ]
        return {"file": fname, "rows": rows, "total_rows": len(corpus.fee_csv_rows)}
    if name == "search_documents":
        return _search(corpus, str(args.get("query", "")))
    return {"error": f"unknown tool: {name}"}
