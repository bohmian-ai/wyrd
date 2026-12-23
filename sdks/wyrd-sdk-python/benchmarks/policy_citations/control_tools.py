"""Control B: the provider's native tool loop over four plain local document tools.

Nothing is attached. The model lists, reads and searches the documents through the tools
until it answers, and cites what it claims to have read; nothing checks the citations
before grading.
"""

from __future__ import annotations

import json
import time
from dataclasses import asdict, dataclass
from typing import Any

import anthropic
import openai
from google import genai
from google.genai import types

from .corpus import (
    ACTIVE_POLICY_FILE,
    FEE_SCHEDULE_FILE,
    PAGE_COUNT,
    SUPERSEDED_POLICY_FILE,
    PolicyCorpus,
    PolicyQuestion,
)
from .grader import ArmAnswer
from .task import (
    CONTROL_ANSWER_SCHEMA,
    GEMINI_THINKING_BUDGET,
    MAX_ITERATIONS,
    MAX_OUTPUT_TOKENS,
    MODELS,
    OPENAI_REASONING,
    SYSTEM_INSTRUCTION,
    Usage,
    api_key,
    question_text,
)

MAX_CSV_ROWS = 60
"""Most rows one ``read_csv_rows`` call returns."""
MAX_SEARCH_HITS = 20
"""Most hits one ``search_documents`` call returns."""


def _object(properties: dict[str, object]) -> dict[str, object]:
    return {
        "type": "object",
        "properties": properties,
        "required": list(properties),
        "additionalProperties": False,
    }


TOOLS: tuple[dict[str, object], ...] = (
    {
        "name": "list_documents",
        "description": "List available policy documents and their page or row counts.",
        "parameters": _object({}),
    },
    {
        "name": "read_pdf_page",
        "description": "Read the full text of one 1-based page from a policy PDF.",
        "parameters": _object(
            {
                "file": {"type": "string", "enum": [ACTIVE_POLICY_FILE, SUPERSEDED_POLICY_FILE]},
                "page": {"type": "integer", "minimum": 1, "maximum": PAGE_COUNT},
            }
        ),
    },
    {
        "name": "read_csv_rows",
        "description": (
            "Read bounded rows from meridian_fee_schedule_v2.csv with 1-based row numbers "
            "(row 1 is the header)."
        ),
        "parameters": _object(
            {
                "file": {"type": "string", "enum": [FEE_SCHEDULE_FILE]},
                "start_row": {"type": "integer", "minimum": 1},
                "limit": {"type": "integer", "minimum": 1, "maximum": MAX_CSV_ROWS},
            }
        ),
    },
    {
        "name": "search_documents",
        "description": (
            "Case-insensitive substring search over every PDF page line and CSV row; "
            "returns matching file, page or row, and the matching text."
        ),
        "parameters": _object({"query": {"type": "string"}}),
    },
)
"""The tools Control B declares, each with its arguments' closed JSON Schema."""


def run_tool(corpus: PolicyCorpus, name: str, arguments: dict[str, Any]) -> dict[str, Any]:
    """Run one tool call; a bad call returns an ``error`` the model can read and correct."""
    if name == "list_documents":
        return {
            "documents": [
                *({"file": file, "kind": "pdf", "pages": PAGE_COUNT} for file, _ in corpus.pdfs()),
                {"file": FEE_SCHEDULE_FILE, "kind": "csv", "rows": len(corpus.fee_csv_rows)},
            ]
        }
    if name == "read_pdf_page":
        file, page = str(arguments.get("file", "")), int(arguments.get("page", 0))
        pages = corpus.pdf_pages(file)
        if pages is None:
            return {"error": f"unknown PDF file: {file}"}
        if not 1 <= page <= len(pages):
            return {"error": f"page {page} out of range 1..{len(pages)}"}
        return {"file": file, "page": page, "text": pages[page - 1]}
    if name == "read_csv_rows":
        file = str(arguments.get("file", ""))
        if file != FEE_SCHEDULE_FILE:
            return {"error": f"unknown CSV file: {file}"}
        rows = corpus.fee_csv_rows
        start = max(1, int(arguments.get("start_row", 1)))
        limit = max(1, min(MAX_CSV_ROWS, int(arguments.get("limit", 25))))
        end = min(len(rows), start + limit - 1)
        return {
            "file": file,
            "rows": [{"row": row, "text": rows[row - 1]} for row in range(start, end + 1)],
            "total_rows": len(rows),
        }
    if name == "search_documents":
        return _search(corpus, str(arguments.get("query", "")))
    return {"error": f"unknown tool: {name}"}


def _search(corpus: PolicyCorpus, query: str) -> dict[str, Any]:
    needle = query.strip().lower()
    if not needle:
        return {"error": "query must not be empty"}
    hits: list[dict[str, object]] = [
        {"file": file, "page": page, "text": line}
        for file, _ in corpus.pdfs()
        for page, text in enumerate(corpus.pdf_pages(file) or (), start=1)
        for line in text.splitlines()
        if needle in line.lower()
    ]
    hits.extend(
        {"file": FEE_SCHEDULE_FILE, "row": row, "text": line}
        for row, line in enumerate(corpus.fee_csv_rows, start=1)
        if needle in line.lower()
    )
    return {"query": query, "hits": hits[:MAX_SEARCH_HITS], "total_hits": len(hits)}


@dataclass(frozen=True)
class ToolCall:
    """One tool call the model made, as the transcript records it."""

    tool: str
    arguments: dict[str, Any]


@dataclass(frozen=True)
class ControlToolsArm:
    """Control B for one model."""

    model: str
    corpus: PolicyCorpus

    def ask(self, question: PolicyQuestion) -> ArmAnswer:
        """Run the tool loop for ``question`` until the model answers or runs out of turns."""
        usage = Usage(self.model, time.monotonic())
        trace: list[ToolCall] = []
        loop = {"openai": self._openai, "anthropic": self._anthropic, "gemini": self._gemini}
        try:
            text = loop[MODELS[self.model]](question_text(question), usage, trace)
            tool_calls = tuple(call.tool for call in trace)
            tool_trace = [asdict(call) for call in trace]
            if text is None:
                return usage.error(
                    f"exceeded max_iterations ({MAX_ITERATIONS})", tool_calls, tool_trace=tool_trace
                )
            return usage.answer(text, tool_calls, tool_trace=tool_trace)
        except Exception as error:  # a failed call is a graded error trial, not a stopped run
            return usage.error(
                f"{type(error).__name__}: {error}", tuple(call.tool for call in trace)
            )

    def _call(self, trace: list[ToolCall], name: str, arguments: dict[str, Any]) -> dict[str, Any]:
        """Run one tool call and record it in ``trace``."""
        trace.append(ToolCall(name, arguments))
        return run_tool(self.corpus, name, arguments)

    def _openai(self, question: str, usage: Usage, trace: list[ToolCall]) -> str | None:
        client = openai.OpenAI(api_key=api_key("openai"))
        tools = [{"type": "function", "strict": True, **tool} for tool in TOOLS]
        conversation: list[object] = [{"role": "user", "content": question}]
        for _ in range(MAX_ITERATIONS):
            response = client.responses.create(
                model=self.model,
                instructions=SYSTEM_INSTRUCTION,
                input=conversation,
                tools=tools,
                reasoning=OPENAI_REASONING,
                max_output_tokens=MAX_OUTPUT_TOKENS,
                text={
                    "format": {
                        "type": "json_schema",
                        "name": "policy_control_answer",
                        "strict": True,
                        "schema": CONTROL_ANSWER_SCHEMA,
                    }
                },
            )
            usage.record_openai(response.usage)
            calls = [item for item in response.output if item.type == "function_call"]
            if not calls:
                return response.output_text
            conversation.extend(item.model_dump(exclude_none=True) for item in response.output)
            for call in calls:
                arguments = json.loads(call.arguments) if call.arguments else {}
                output = json.dumps(self._call(trace, call.name, arguments))
                conversation.append(
                    {"type": "function_call_output", "call_id": call.call_id, "output": output}
                )
        return None

    def _anthropic(self, question: str, usage: Usage, trace: list[ToolCall]) -> str | None:
        client = anthropic.Anthropic(api_key=api_key("anthropic"))
        tools = [
            {
                "name": tool["name"],
                "description": tool["description"],
                "input_schema": tool["parameters"],
            }
            for tool in TOOLS
        ]
        messages: list[object] = [{"role": "user", "content": question}]
        for _ in range(MAX_ITERATIONS):
            response = client.messages.create(
                model=self.model,
                max_tokens=MAX_OUTPUT_TOKENS,
                system=SYSTEM_INSTRUCTION,
                tools=tools,
                messages=messages,
                output_config={"format": {"type": "json_schema", "schema": CONTROL_ANSWER_SCHEMA}},
            )
            usage.record_anthropic(response.usage)
            calls = [block for block in response.content if block.type == "tool_use"]
            if not calls:
                return "".join(block.text for block in response.content if block.type == "text")
            messages.append(
                {"role": "assistant", "content": [block.model_dump() for block in response.content]}
            )
            results = [
                {
                    "type": "tool_result",
                    "tool_use_id": call.id,
                    "content": json.dumps(self._call(trace, call.name, dict(call.input))),
                }
                for call in calls
            ]
            messages.append({"role": "user", "content": results})
        return None

    def _gemini(self, question: str, usage: Usage, trace: list[ToolCall]) -> str | None:
        client = genai.Client(api_key=api_key("gemini"))
        declarations = [
            types.FunctionDeclaration(
                name=str(tool["name"]),
                description=str(tool["description"]),
                parameters_json_schema=tool["parameters"],
            )
            for tool in TOOLS
        ]
        contents = [types.Content(role="user", parts=[types.Part.from_text(text=question)])]
        for _ in range(MAX_ITERATIONS):
            response = client.models.generate_content(
                model=self.model,
                contents=contents,
                config=types.GenerateContentConfig(
                    system_instruction=SYSTEM_INSTRUCTION,
                    tools=[types.Tool(function_declarations=declarations)],
                    response_mime_type="application/json",
                    response_json_schema=CONTROL_ANSWER_SCHEMA,
                    max_output_tokens=MAX_OUTPUT_TOKENS,
                    thinking_config=types.ThinkingConfig(thinking_budget=GEMINI_THINKING_BUDGET),
                ),
            )
            usage.record_gemini(response.usage_metadata)
            calls = response.function_calls or []
            if not calls:
                return response.text or ""
            if response.candidates and response.candidates[0].content is not None:
                contents.append(response.candidates[0].content)
            results = [
                types.Part.from_function_response(
                    name=call.name or "",
                    response=self._call(trace, call.name or "", dict(call.args or {})),
                )
                for call in calls
            ]
            contents.append(types.Content(role="user", parts=results))
        return None
