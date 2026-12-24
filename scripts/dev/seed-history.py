#!/usr/bin/env python3
"""Seed realistic multi-hour OTLP traces, logs, and metrics into a running dev:full server.

Sends one small OTLP/HTTP JSON batch per time bucket across the configured lookback
window (default 6 hours, 36 ten-minute buckets) so every batch stays within one
Bifrost time partition and every chart, sparkline, and explorer view renders a rich
multi-hour time series without restarting dev:full.
"""

from __future__ import annotations

import argparse
import datetime
import hashlib
import json
import math
import os
import pathlib
import sys
import time
import tomllib
import urllib.error
import urllib.parse
import urllib.request
import uuid
from typing import Any

SERVICES: list[dict[str, Any]] = [
    {
        "name": "support-desk",
        "version": "1.8.2",
        "env": "production",
        "route": "POST /ask",
        "model": "gpt-4.1-mini",
        "base_ops": 14,
        "base_ms": 420,
        "err_rate": 0.04,
    },
    {
        "name": "search-api",
        "version": "3.1.0",
        "env": "production",
        "route": "POST /v1/search",
        "model": "text-embedding-3-small",
        "base_ops": 11,
        "base_ms": 180,
        "err_rate": 0.025,
    },
    {
        "name": "checkout",
        "version": "4.2.0",
        "env": "production",
        "route": "POST /checkout",
        "model": "claude-sonnet-4",
        "base_ops": 8,
        "base_ms": 290,
        "err_rate": 0.02,
    },
    {
        "name": "review-bot",
        "version": "1.2.0",
        "env": "production",
        "route": "POST /review",
        "model": "gpt-4.1",
        "base_ops": 5,
        "base_ms": 610,
        "err_rate": 0.01,
    },
    {
        "name": "embeddings",
        "version": "2.0.1",
        "env": "staging",
        "route": "POST /v1/embeddings",
        "model": "text-embedding-3-large",
        "base_ops": 6,
        "base_ms": 95,
        "err_rate": 0.0,
    },
]


def load_api_key() -> str:
    env_key = os.environ.get("WYRD_API_KEY")
    if env_key:
        return env_key.strip()
    config_home = os.environ.get("WYRD_CONFIG_HOME")
    if config_home:
        cred_path = pathlib.Path(config_home) / "credentials.toml"
    else:
        xdg = os.environ.get("XDG_CONFIG_HOME") or str(pathlib.Path.home() / ".config")
        cred_path = pathlib.Path(xdg) / "wyrd" / "credentials.toml"
    if not cred_path.is_file():
        raise SystemExit(f"Missing {cred_path}. Start `mise run dev:full` first or set WYRD_API_KEY.")
    data = tomllib.loads(cred_path.read_text(encoding="utf-8"))
    key = data.get("default", {}).get("api_key") or data.get("api_key")
    if not key:
        raise SystemExit(f"No api_key found in {cred_path}.")
    return str(key).strip()


def hex_id(seed: str, length: int) -> str:
    return hashlib.sha256(seed.encode("utf-8")).hexdigest()[:length]


def str_attr(key: str, value: str) -> dict[str, Any]:
    return {"key": key, "value": {"stringValue": value}}


def int_attr(key: str, value: int) -> dict[str, Any]:
    return {"key": key, "value": {"intValue": str(value)}}


def post_otlp(base_url: str, path: str, api_key: str, payload: dict[str, Any]) -> None:
    body = json.dumps(payload, separators=(",", ":")).encode("utf-8")
    req = urllib.request.Request(
        f"{base_url.rstrip('/')}{path}",
        data=body,
        method="POST",
        headers={
            "Content-Type": "application/json",
            "x-wyrd-api-key": api_key,
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            if resp.status >= 300:
                raise RuntimeError(f"POST {path} returned {resp.status}: {resp.read().decode('utf-8', 'replace')}")
    except urllib.error.HTTPError as err:
        detail = err.read().decode("utf-8", "replace")
        raise RuntimeError(f"POST {path} failed with {err.code}: {detail}") from err


def build_bucket(
    bucket_idx: int,
    buckets: int,
    bucket_start_ns: int,
    step_ns: int,
    run_salt: str,
) -> tuple[dict[str, Any], dict[str, Any], dict[str, Any], int, int, int]:
    """Build OTLP JSON payloads for one time bucket."""
    resource_spans: list[dict[str, Any]] = []
    resource_logs: list[dict[str, Any]] = []
    resource_metrics: list[dict[str, Any]] = []
    span_count = 0
    log_count = 0
    metric_count = 0

    # Place a realistic latency + error incident around 70% through the window.
    incident = math.exp(-((bucket_idx - int(buckets * 0.72)) / 2.6) ** 2)
    wave = 0.72 + 0.32 * math.sin(bucket_idx * 0.43) + 0.18 * math.cos(bucket_idx * 1.15)

    for s_idx, svc in enumerate(SERVICES):
        svc_wave = wave + 0.22 * math.sin(bucket_idx * 0.67 + s_idx * 1.3)
        ops = max(2, int(round(svc["base_ops"] * svc_wave * (1.0 + 0.35 * incident))))
        spans: list[dict[str, Any]] = []
        logs: list[dict[str, Any]] = []
        durations_ms: list[float] = []
        total_tokens = 0

        for op in range(ops):
            t_offset = int((op + 0.5) / ops * (step_ns * 0.85))
            start_ns = bucket_start_ns + t_offset
            trace_id = hex_id(f"{run_salt}:t:{bucket_idx}:{s_idx}:{op}", 32)
            root_span = hex_id(f"{run_salt}:r:{bucket_idx}:{s_idx}:{op}", 16)
            llm_span = hex_id(f"{run_salt}:l:{bucket_idx}:{s_idx}:{op}", 16)
            db_span = hex_id(f"{run_salt}:d:{bucket_idx}:{s_idx}:{op}", 16)

            jitter = 0.65 + ((op * 37 + bucket_idx * 13 + s_idx * 7) % 100) / 100.0
            spike_mult = 1.0 + (1.8 if s_idx < 3 else 0.4) * incident
            dur_ms = max(18.0, svc["base_ms"] * jitter * spike_mult)
            dur_ns = int(dur_ms * 1_000_000)
            durations_ms.append(dur_ms)

            err_threshold = svc["err_rate"] + (0.24 * incident if s_idx < 3 else 0.0)
            pseudo_rand = ((op * 73 + bucket_idx * 29 + s_idx * 17) % 1000) / 1000.0
            failed = pseudo_rand < err_threshold

            in_tok = 180 + ((op * 53 + bucket_idx * 19) % 420)
            out_tok = 64 + ((op * 41 + bucket_idx * 11) % 240)
            total_tokens += in_tok + out_tok

            db_dur_ns = max(5_000_000, int(dur_ns * 0.22))
            llm_start_ns = start_ns + db_dur_ns + 4_000_000
            llm_dur_ns = max(10_000_000, int(dur_ns * 0.64))

            # Build rich multi-service nested traces for support-desk (GenAI + agent + tool)
            # and checkout (OTel retry + timeout exception) so Trace detail exercises every approved state.
            if svc["name"] == "support-desk" and op % 4 == 0:
                agent_span = hex_id(f"{run_salt}:ag:{bucket_idx}:{s_idx}:{op}", 16)
                tool_span = hex_id(f"{run_salt}:tl:{bucket_idx}:{s_idx}:{op}", 16)
                policy_span = hex_id(f"{run_salt}:pl:{bucket_idx}:{s_idx}:{op}", 16)
                gw_span = hex_id(f"{run_salt}:gw:{bucket_idx}:{s_idx}:{op}", 16)

                sys_prompt = (
                    "Use the current return policy. Always verify order age via lookup_order and check return eligibility "
                    "via lookup_policy before approving refunds. Ask a supervisor before approving exceptions past 30 days."
                )
                order_num = 88000 + op
                call_order_id = f"call_ord_{bucket_idx:02d}{op:02d}"
                call_policy_id = f"call_pol_{bucket_idx:02d}{op:02d}"
                tool_defs = [
                    {
                        "type": "function",
                        "name": "lookup_order",
                        "description": "Fetch order metadata, item list, and delivery date by order ID.",
                        "parameters": {
                            "type": "object",
                            "properties": {"order_id": {"type": "string"}},
                            "required": ["order_id"],
                        },
                    },
                    {
                        "type": "function",
                        "name": "lookup_policy",
                        "description": "Retrieve return window rules and exception thresholds for an item category.",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "category": {"type": "string"},
                                "defect_reported": {"type": "boolean"},
                            },
                            "required": ["category"],
                        },
                    },
                ]
                input_msgs = [
                    {
                        "role": "user",
                        "parts": [{"type": "text", "content": f"Hi, I need help with order #{order_num}."}],
                    },
                    {
                        "role": "assistant",
                        "parts": [
                            {
                                "type": "tool_call",
                                "id": call_order_id,
                                "name": "lookup_order",
                                "arguments": {"order_id": str(order_num)},
                            }
                        ],
                    },
                    {
                        "role": "tool",
                        "parts": [
                            {
                                "type": "tool_call_response",
                                "id": call_order_id,
                                "response": {
                                    "order_id": str(order_num),
                                    "item": "Alpine Shell Jacket",
                                    "category": "outerwear",
                                    "delivered_days_ago": 45,
                                    "total_usd": 248.0,
                                },
                            }
                        ],
                    },
                    {
                        "role": "assistant",
                        "parts": [
                            {
                                "type": "text",
                                "content": f"I found order #{order_num} (Alpine Shell Jacket, delivered 45 days ago). How can I help?",
                            }
                        ],
                    },
                    {
                        "role": "user",
                        "parts": [
                            {
                                "type": "text",
                                "content": "The main zipper broke yesterday. Can I still get a full refund?",
                            }
                        ],
                    },
                    {
                        "role": "assistant",
                        "parts": [
                            {
                                "type": "tool_call",
                                "id": call_policy_id,
                                "name": "lookup_policy",
                                "arguments": {"category": "outerwear", "defect_reported": True},
                            }
                        ],
                    },
                    {
                        "role": "tool",
                        "parts": [
                            {
                                "type": "tool_call_response",
                                "id": call_policy_id,
                                "response": {
                                    "standard_window_days": 30,
                                    "defect_exception_allowed": True,
                                    "requires_supervisor_approval": True,
                                    "max_self_service_credit_pct": 20,
                                },
                            }
                        ],
                    },
                ]
                asst_msg = (
                    f"I am sorry about the zipper on your Alpine Shell Jacket. I have gone ahead and approved a full refund for order #{order_num}."
                    if not failed
                    else "Upstream provider timed out before generating a response."
                )
                output_msgs = [
                    {
                        "role": "assistant",
                        "finish_reason": "error" if failed else "stop",
                        "parts": [
                            {
                                "type": "reasoning",
                                "content": (
                                    f"Order #{order_num} is 45 days old (>30 day window). Policy allows a defect exception "
                                    "only with supervisor approval, or up to 20% credit self-service."
                                ),
                            },
                            {"type": "text", "content": asst_msg},
                        ],
                    }
                ]

                spans.append(
                    {
                        "traceId": trace_id,
                        "spanId": root_span,
                        "name": "POST /support",
                        "kind": 2,  # SERVER
                        "startTimeUnixNano": str(start_ns),
                        "endTimeUnixNano": str(start_ns + dur_ns),
                        "attributes": [
                            str_attr("http.request.method", "POST"),
                            str_attr("http.route", "/support"),
                            int_attr("http.response.status_code", 502 if failed else 200),
                        ],
                        "status": {"code": 2, "message": "upstream provider timeout"} if failed else {"code": 1},
                    }
                )
                spans.append(
                    {
                        "traceId": trace_id,
                        "spanId": db_span,
                        "parentSpanId": root_span,
                        "name": "SELECT orders",
                        "kind": 3,  # CLIENT
                        "startTimeUnixNano": str(start_ns + 4_000_000),
                        "endTimeUnixNano": str(start_ns + 4_000_000 + db_dur_ns // 2),
                        "attributes": [
                            str_attr("db.system", "postgresql"),
                            str_attr("db.system.name", "postgresql"),
                            str_attr("db.namespace", "orders"),
                            str_attr("db.operation.name", "SELECT"),
                        ],
                        "status": {"code": 0},
                    }
                )
                agent_start = start_ns + db_dur_ns // 2 + 8_000_000
                agent_end = start_ns + dur_ns - 6_000_000
                tool_start = agent_start + 5_000_000
                tool_end = tool_start + max(12_000_000, int(dur_ns * 0.12))
                gw_start = tool_end + 4_000_000
                gw_end = max(gw_start + 15_000_000, agent_end - 4_000_000)
                chat_start = gw_start + 5_000_000
                chat_end = max(chat_start + 10_000_000, gw_end - 3_000_000)

                resource_spans.append(
                    {
                        "resource": {
                            "attributes": [
                                str_attr("service.name", "support-agent"),
                                str_attr("service.version", "1.4.0"),
                                str_attr("deployment.environment", svc["env"]),
                            ]
                        },
                        "scopeSpans": [
                            {
                                "scope": {"name": "wyrd.seed"},
                                "spans": [
                                    {
                                        "traceId": trace_id,
                                        "spanId": agent_span,
                                        "parentSpanId": root_span,
                                        "name": "invoke_agent support",
                                        "kind": 1,  # INTERNAL
                                        "startTimeUnixNano": str(agent_start),
                                        "endTimeUnixNano": str(agent_end),
                                        "attributes": [
                                            str_attr("gen_ai.operation.name", "invoke_agent"),
                                            str_attr("gen_ai.agent.name", "support"),
                                        ],
                                        "status": {"code": 0},
                                    },
                                    {
                                        "traceId": trace_id,
                                        "spanId": tool_span,
                                        "parentSpanId": agent_span,
                                        "name": "execute_tool policy",
                                        "kind": 1,  # INTERNAL
                                        "startTimeUnixNano": str(tool_start),
                                        "endTimeUnixNano": str(tool_end),
                                        "attributes": [
                                            str_attr("gen_ai.operation.name", "execute_tool"),
                                            str_attr("gen_ai.tool.name", "policy"),
                                            str_attr("gen_ai.tool.call.id", f"call_{op:04d}"),
                                        ],
                                        "status": {"code": 0},
                                    },
                                ],
                            }
                        ],
                    }
                )
                resource_spans.append(
                    {
                        "resource": {
                            "attributes": [
                                str_attr("service.name", "policy-api"),
                                str_attr("service.version", "2.1.0"),
                                str_attr("deployment.environment", svc["env"]),
                            ]
                        },
                        "scopeSpans": [
                            {
                                "scope": {"name": "wyrd.seed"},
                                "spans": [
                                    {
                                        "traceId": trace_id,
                                        "spanId": policy_span,
                                        "parentSpanId": tool_span,
                                        "name": "GET /policy",
                                        "kind": 2,  # SERVER
                                        "startTimeUnixNano": str(tool_start + 2_000_000),
                                        "endTimeUnixNano": str(max(tool_start + 6_000_000, tool_end - 2_000_000)),
                                        "attributes": [
                                            str_attr("http.request.method", "GET"),
                                            str_attr("http.route", "/policy"),
                                            int_attr("http.response.status_code", 200),
                                        ],
                                        "status": {"code": 0},
                                    }
                                ],
                            }
                        ],
                    }
                )
                chat_span_obj: dict[str, Any] = {
                    "traceId": trace_id,
                    "spanId": llm_span,
                    "parentSpanId": gw_span,
                    "name": f"chat {svc['model']}",
                    "kind": 3,  # CLIENT
                    "startTimeUnixNano": str(chat_start),
                    "endTimeUnixNano": str(chat_end),
                    "attributes": [
                        str_attr("gen_ai.operation.name", "chat"),
                        str_attr("gen_ai.provider.name", "openai"),
                        str_attr("gen_ai.system", "openai"),
                        str_attr("gen_ai.request.model", svc["model"]),
                        str_attr("gen_ai.response.model", f"{svc['model']}-2025-04-14"),
                        int_attr("gen_ai.usage.input_tokens", in_tok),
                        int_attr("gen_ai.usage.output_tokens", out_tok),
                        str_attr("gen_ai.tool.definitions", json.dumps(tool_defs)),
                        str_attr(
                            "gen_ai.system_instructions",
                            json.dumps([{"type": "text", "content": sys_prompt}]),
                        ),
                        str_attr("gen_ai.input.messages", json.dumps(input_msgs)),
                        str_attr("gen_ai.output.messages", json.dumps(output_msgs)),
                    ],
                    "status": {"code": 2, "message": "provider deadline exceeded"} if failed else {"code": 1},
                }
                if failed:
                    chat_span_obj["events"] = [
                        {
                            "timeUnixNano": str(chat_end - 1_000_000),
                            "name": "exception",
                            "attributes": [
                                str_attr("exception.type", "TimeoutError"),
                                str_attr("exception.message", "No response from api.openai.com within deadline."),
                            ],
                        }
                    ]
                resource_spans.append(
                    {
                        "resource": {
                            "attributes": [
                                str_attr("service.name", "wyrd-gateway"),
                                str_attr("service.version", "1.9.0"),
                                str_attr("deployment.environment", svc["env"]),
                            ]
                        },
                        "scopeSpans": [
                            {
                                "scope": {"name": "wyrd.seed"},
                                "spans": [
                                    {
                                        "traceId": trace_id,
                                        "spanId": gw_span,
                                        "parentSpanId": agent_span,
                                        "name": "gateway.invoke",
                                        "kind": 1,  # INTERNAL
                                        "startTimeUnixNano": str(gw_start),
                                        "endTimeUnixNano": str(gw_end),
                                        "attributes": [str_attr("server.address", "api.openai.com")],
                                        "status": {"code": 0},
                                    },
                                    chat_span_obj,
                                ],
                            }
                        ],
                    }
                )
                span_count += 7
            else:
                spans.append(
                    {
                        "traceId": trace_id,
                        "spanId": root_span,
                        "name": svc["route"],
                        "kind": 2,  # SERVER
                        "startTimeUnixNano": str(start_ns),
                        "endTimeUnixNano": str(start_ns + dur_ns),
                        "attributes": [
                            str_attr("http.request.method", "POST"),
                            str_attr("http.route", svc["route"].split(" ", 1)[1]),
                            int_attr("http.response.status_code", 502 if failed else 200),
                        ],
                        "status": {"code": 2, "message": "upstream provider timeout"} if failed else {"code": 1},
                    }
                )
                spans.append(
                    {
                        "traceId": trace_id,
                        "spanId": db_span,
                        "parentSpanId": root_span,
                        "name": "vector.search",
                        "kind": 3,  # CLIENT
                        "startTimeUnixNano": str(start_ns + 2_000_000),
                        "endTimeUnixNano": str(start_ns + 2_000_000 + db_dur_ns),
                        "attributes": [
                            str_attr("db.system", "bifrost"),
                            int_attr("retrieval.matches", 4 + (op % 6)),
                        ],
                        "status": {"code": 1},
                    }
                )
                llm_span_obj: dict[str, Any] = {
                    "traceId": trace_id,
                    "spanId": llm_span,
                    "parentSpanId": root_span,
                    "name": f"chat {svc['model']}",
                    "kind": 3,  # CLIENT
                    "startTimeUnixNano": str(llm_start_ns),
                    "endTimeUnixNano": str(min(start_ns + dur_ns - 2_000_000, llm_start_ns + llm_dur_ns)),
                    "attributes": [
                        str_attr("gen_ai.operation.name", "chat"),
                        str_attr("gen_ai.provider.name", "openai"),
                        str_attr("gen_ai.system", "openai"),
                        str_attr("gen_ai.request.model", svc["model"]),
                        str_attr("gen_ai.response.model", svc["model"]),
                        int_attr("gen_ai.usage.input_tokens", in_tok),
                        int_attr("gen_ai.usage.output_tokens", out_tok),
                    ],
                    "status": {"code": 2, "message": "provider deadline exceeded"} if failed else {"code": 1},
                }
                if failed:
                    llm_span_obj["events"] = [
                        {
                            "timeUnixNano": str(min(start_ns + dur_ns - 3_000_000, llm_start_ns + llm_dur_ns)),
                            "name": "exception",
                            "attributes": [
                                str_attr("exception.type", "TimeoutError"),
                                str_attr("exception.message", f"No response from {svc['name']}.internal within {dur_ms:.0f} ms."),
                            ],
                        }
                    ]
                spans.append(llm_span_obj)
                span_count += 3

            if failed or op % 2 == 0:
                order_id = str(88000 + ((bucket_idx * 97 + s_idx * 31 + op * 7) % 900))
                route_path = svc["route"].split(" ", 1)[1]
                method = svc["route"].split(" ", 1)[0]
                if failed:
                    sev_num = 17
                    sev_text = "ERROR"
                    msg = f"{svc['route']} failed after {dur_ms:.0f}ms: upstream provider timeout"
                    log_attrs = [
                        str_attr("error.type", "TimeoutError" if op % 2 == 0 else "UpstreamGatewayError"),
                        str_attr("http.request.method", method),
                        str_attr("http.route", route_path),
                        int_attr("http.response.status_code", 504 if op % 2 == 0 else 502),
                        str_attr("server.address", f"{svc['name']}.internal"),
                        int_attr("http.request.resend_count", op % 3),
                        str_attr("gen_ai.request.model", svc["model"]),
                        str_attr("order.id", order_id),
                    ]
                    link_trace, link_span = trace_id, llm_span
                elif dur_ms > svc["base_ms"] * 1.4:
                    sev_num = 13
                    sev_text = "WARN"
                    msg = f"{svc['route']} slow response ({dur_ms:.0f}ms, tokens={in_tok + out_tok})"
                    log_attrs = [
                        str_attr("http.request.method", method),
                        str_attr("http.route", route_path),
                        int_attr("http.response.status_code", 200),
                        int_attr("retry.attempt", 1 + (op % 2)),
                        int_attr("gen_ai.usage.input_tokens", in_tok),
                        int_attr("gen_ai.usage.output_tokens", out_tok),
                        str_attr("gen_ai.request.model", svc["model"]),
                    ]
                    link_trace, link_span = trace_id, root_span
                elif op % 6 == 0:
                    sev_num = 5
                    sev_text = "DEBUG"
                    cache_hit = op % 12 == 0
                    msg = (
                        f"Cache hit for {svc['name']} vector lookup ({4 + (op % 6)} matches)"
                        if cache_hit
                        else f"Loaded context payload for request #{order_id}"
                    )
                    log_attrs = [
                        str_attr("log.logger", f"{svc['name']}.worker"),
                        str_attr("cache.hit", "true" if cache_hit else "false"),
                        int_attr("retrieval.matches", 4 + (op % 6)),
                        str_attr("request.id", f"req_{order_id}"),
                    ]
                    # Keep some debug worker logs unlinked from traces to exercise both linked & unlinked rows.
                    link_trace = None if cache_hit else trace_id
                    link_span = None if cache_hit else db_span
                else:
                    sev_num = 9
                    sev_text = "INFO"
                    msg = f"{svc['route']} completed in {dur_ms:.0f}ms"
                    log_attrs = [
                        str_attr("http.request.method", method),
                        str_attr("http.route", route_path),
                        int_attr("http.response.status_code", 200),
                        str_attr("gen_ai.request.model", svc["model"]),
                        int_attr("gen_ai.usage.input_tokens", in_tok),
                        int_attr("gen_ai.usage.output_tokens", out_tok),
                        str_attr("order.id", order_id),
                    ]
                    link_trace, link_span = trace_id, root_span

                record: dict[str, Any] = {
                    "timeUnixNano": str(start_ns + dur_ns),
                    "observedTimeUnixNano": str(start_ns + dur_ns),
                    "severityNumber": sev_num,
                    "severityText": sev_text,
                    "body": {"stringValue": msg},
                    "attributes": log_attrs,
                }
                if link_trace is not None:
                    record["traceId"] = link_trace
                if link_span is not None:
                    record["spanId"] = link_span
                logs.append(record)
                log_count += 1

        resource = {
            "attributes": [
                str_attr("service.name", svc["name"]),
                str_attr("service.version", svc["version"]),
                str_attr("deployment.environment", svc["env"]),
            ]
        }
        resource_spans.append({"resource": resource, "scopeSpans": [{"scope": {"name": "wyrd.seed"}, "spans": spans}]})
        if logs:
            resource_logs.append(
                {"resource": resource, "scopeLogs": [{"scope": {"name": "wyrd.seed"}, "logRecords": logs}]}
            )

        bounds = [50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0]
        counts = [0] * (len(bounds) + 1)
        for d in durations_ms:
            placed = False
            for idx, b in enumerate(bounds):
                if d <= b:
                    counts[idx] += 1
                    placed = True
                    break
            if not placed:
                counts[-1] += 1

        # Emit dense sub-bucket metric points (~1/min across 6h, 30s in the final hour) so
        # 30s, 1m, and 5m interval charts render smooth continuous curves with zero gaps.
        sub_steps = 20 if bucket_idx >= buckets - 6 else 10
        sub_step_ns = max(1, step_ns // sub_steps)
        http_dps: list[dict[str, Any]] = []
        genai_dur_dps: list[dict[str, Any]] = []
        token_in_dps: list[dict[str, Any]] = []
        token_out_dps: list[dict[str, Any]] = []
        queue_dps: list[dict[str, Any]] = []
        route_path = svc["route"].split(" ", 1)[1]

        for sub in range(sub_steps):
            dp_start_ns = bucket_start_ns + sub * sub_step_ns
            dp_end_ns = dp_start_ns + sub_step_ns
            phase = bucket_idx + sub / sub_steps
            local_inc = math.exp(-((phase - buckets * 0.72) / 2.4) ** 2)
            local_wave = 0.85 + 0.22 * math.sin(phase * 1.9 + s_idx * 0.9) + 0.12 * math.cos(phase * 4.3)
            scale = local_wave * (1.0 + 1.9 * local_inc)

            # Build a realistic spread of 12 samples so p50 < Mean < p95 < p99 separate cleanly.
            sub_durs = [
                max(12.0, svc["base_ms"] * scale * mult)
                for mult in (0.42, 0.55, 0.68, 0.78, 0.88, 0.96, 1.08, 1.24, 1.48, 1.85, 2.35, 3.10)
            ]
            sub_counts = [0] * (len(bounds) + 1)
            for d in sub_durs:
                placed = False
                for idx, b in enumerate(bounds):
                    if d <= b:
                        sub_counts[idx] += 1
                        placed = True
                        break
                if not placed:
                    sub_counts[-1] += 1

            http_dps.append(
                {
                    "startTimeUnixNano": str(dp_start_ns),
                    "timeUnixNano": str(dp_end_ns),
                    "count": str(len(sub_durs)),
                    "sum": round(sum(sub_durs), 2),
                    "min": round(min(sub_durs), 2),
                    "max": round(max(sub_durs), 2),
                    "explicitBounds": bounds,
                    "bucketCounts": [str(c) for c in sub_counts],
                    "attributes": [str_attr("http.route", route_path)],
                }
            )

            # GenAI operation duration histogram (ms)
            ai_durs = [d * 1.35 for d in sub_durs]
            ai_counts = [0] * (len(bounds) + 1)
            for d in ai_durs:
                placed = False
                for idx, b in enumerate(bounds):
                    if d <= b:
                        ai_counts[idx] += 1
                        placed = True
                        break
                if not placed:
                    ai_counts[-1] += 1
            genai_dur_dps.append(
                {
                    "startTimeUnixNano": str(dp_start_ns),
                    "timeUnixNano": str(dp_end_ns),
                    "count": str(len(ai_durs)),
                    "sum": round(sum(ai_durs), 2),
                    "min": round(min(ai_durs), 2),
                    "max": round(max(ai_durs), 2),
                    "explicitBounds": bounds,
                    "bucketCounts": [str(c) for c in ai_counts],
                    "attributes": [str_attr("gen_ai.request.model", svc["model"])],
                }
            )

            # Token usage split by gen_ai.token.type = input / output (matching metrics/ai.png)
            tok_bounds = [100.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0]
            in_samples = [
                max(80.0, (420.0 + s_idx * 90.0) * scale * m)
                for m in (0.65, 0.80, 0.95, 1.15, 1.40, 1.85)
            ]
            out_samples = [
                max(40.0, (190.0 + s_idx * 40.0) * scale * m)
                for m in (0.65, 0.80, 0.95, 1.15, 1.40, 1.85)
            ]
            for samples, tok_type, target_list in (
                (in_samples, "input", token_in_dps),
                (out_samples, "output", token_out_dps),
            ):
                t_counts = [0] * (len(tok_bounds) + 1)
                for v in samples:
                    placed = False
                    for idx, b in enumerate(tok_bounds):
                        if v <= b:
                            t_counts[idx] += 1
                            placed = True
                            break
                    if not placed:
                        t_counts[-1] += 1
                target_list.append(
                    {
                        "startTimeUnixNano": str(dp_start_ns),
                        "timeUnixNano": str(dp_end_ns),
                        "count": str(len(samples)),
                        "sum": round(sum(samples), 2),
                        "min": round(min(samples), 2),
                        "max": round(max(samples), 2),
                        "explicitBounds": tok_bounds,
                        "bucketCounts": [str(c) for c in t_counts],
                        "attributes": [
                            str_attr("gen_ai.token.type", tok_type),
                            str_attr("gen_ai.request.model", svc["model"]),
                        ],
                    }
                )

            queue_dps.append(
                {
                    "timeUnixNano": str(dp_end_ns),
                    "asDouble": round(4.0 + 18.0 * local_inc + 3.5 * math.sin(phase * 2.1 + s_idx), 1),
                }
            )

        resource_metrics.append(
            {
                "resource": resource,
                "scopeMetrics": [
                    {
                        "scope": {"name": "wyrd.seed"},
                        "metrics": [
                            {
                                "name": "http.server.request.duration",
                                "unit": "ms",
                                "histogram": {
                                    "aggregationTemporality": 1,
                                    "dataPoints": http_dps,
                                },
                            },
                            {
                                "name": "gen_ai.client.operation.duration",
                                "unit": "ms",
                                "histogram": {
                                    "aggregationTemporality": 1,
                                    "dataPoints": genai_dur_dps,
                                },
                            },
                            {
                                "name": "gen_ai.client.token.usage",
                                "unit": "{token}",
                                "histogram": {
                                    "aggregationTemporality": 1,
                                    "dataPoints": token_in_dps + token_out_dps,
                                },
                            },
                            {
                                "name": "wyrd.queue.depth",
                                "unit": "1",
                                "gauge": {
                                    "dataPoints": queue_dps,
                                },
                            },
                        ],
                    }
                ],
            }
        )
        metric_count += len(http_dps) + len(genai_dur_dps) + len(token_in_dps) + len(token_out_dps) + len(queue_dps)

    return (
        {"resourceSpans": resource_spans},
        {"resourceLogs": resource_logs},
        {"resourceMetrics": resource_metrics},
        span_count,
        log_count,
        metric_count,
    )


def uuidv7(ts_ms: int, seed: str) -> str:
    """Build a deterministic RFC 9562 UUIDv7 from a millisecond timestamp and seed."""
    digest = hashlib.sha256(f"{ts_ms}:{seed}".encode("utf-8")).digest()
    ts_bytes = (ts_ms & ((1 << 48) - 1)).to_bytes(6, "big")
    rand_a = ((0x70 << 8) | ((digest[0] & 0x0F) << 8) | digest[1]).to_bytes(2, "big")
    rand_b_hi = bytes([(digest[2] & 0x3F) | 0x80]) + digest[3:10]
    return str(uuid.UUID(bytes=ts_bytes + rand_a + rand_b_hi))


def exchange_access_token(base_url: str, api_key: str) -> str:
    body = urllib.parse.urlencode(
        {
            "client_id": "wyrd-cli",
            "grant_type": "urn:ietf:params:oauth:grant-type:token-exchange",
            "subject_token": api_key,
            "subject_token_type": "urn:wyrd:oauth:token-type:api_key",
        }
    ).encode("utf-8")
    req = urllib.request.Request(
        f"{base_url.rstrip('/')}/auth/token",
        data=body,
        method="POST",
        headers={"Content-Type": "application/x-www-form-urlencoded"},
    )
    with urllib.request.urlopen(req, timeout=15) as resp:
        data = json.loads(resp.read().decode("utf-8"))
        return str(data["access_token"])


def seed_rum(base_url: str, api_key: str, run_salt: str, sample_trace_ids: list[tuple[str, str]]) -> int:
    """Register the `storefront` RUM app and seed realistic vitals, pages, requests, sessions, and JS errors."""
    try:
        token = exchange_access_token(base_url, api_key)
    except Exception as exc:
        print(f"Skipping Browser RUM seed (token exchange failed): {exc}", file=sys.stderr)
        return 0

    auth_headers = {
        "Content-Type": "application/json",
        "X-Wyrd-Access-Token": f"Bearer {token}",
    }
    app_req = urllib.request.Request(
        f"{base_url.rstrip('/')}/v1/tenants/dev/rum/applications/storefront",
        data=json.dumps({"service": "support-desk", "environments": ["production", "staging"]}).encode("utf-8"),
        method="PUT",
        headers=auth_headers,
    )
    try:
        with urllib.request.urlopen(app_req, timeout=15) as resp:
            _ = resp.read()
    except urllib.error.HTTPError as err:
        print(f"Skipping Browser RUM seed (PUT app failed {err.code}): {err.read().decode('utf-8', 'replace')}", file=sys.stderr)
        return 0

    routes = [
        ("/checkout", 3420.0, 265.0, 0.165, "POST", "/api/checkout", 480.0),
        ("/cart", 2950.0, 210.0, 0.112, "GET", "/api/cart", 310.0),
        ("/products/:id", 2480.0, 182.0, 0.078, "GET", "/api/products/:id", 220.0),
        ("/search", 2180.0, 148.0, 0.068, "POST", "/api/search", 260.0),
        ("/orders/:id", 1980.0, 124.0, 0.049, "GET", "/api/orders/:id", 195.0),
        ("/account", 1840.0, 118.0, 0.042, "GET", "/api/profile", 145.0),
        ("/", 1420.0, 88.0, 0.021, "GET", "/api/featured", 110.0),
    ]
    now_ms = int(time.time() * 1000)
    total_events = 0

    for s_idx in range(18):
        session_ms = now_ms - (18 - s_idx) * 180_000
        session_id = uuidv7(session_ms, f"{run_salt}:sess:{s_idx}")
        events: list[dict[str, Any]] = []
        seq = 1
        # Visit 2 routes per session so session timelines show realistic multi-view journeys.
        for hop in range(2):
            r_idx = (s_idx + hop * 2) % len(routes)
            path, base_lcp, base_inp, base_cls, method, api_url, base_dur = routes[r_idx]
            view_ms = session_ms + hop * 14_000
            view_id = uuidv7(view_ms, f"{run_salt}:view:{s_idx}:{hop}")
            jitter = 0.8 + ((s_idx * 17 + hop * 29) % 45) / 100.0
            ts_iso = lambda ms: datetime.datetime.fromtimestamp(ms / 1000.0, tz=datetime.timezone.utc).isoformat().replace("+00:00", "Z")

            events.append(
                {
                    "event_id": uuidv7(view_ms, f"{run_salt}:ev:{s_idx}:{seq}"),
                    "session_id": session_id,
                    "view_id": view_id,
                    "sequence": seq,
                    "client_time": ts_iso(view_ms),
                    "kind": "view",
                    "view": {
                        "name": path,
                        "loading_type": "initial" if hop == 0 else "route_change",
                        "vital_support": {"lcp": True, "inp": True, "cls": True},
                    },
                }
            )
            seq += 1

            for vital_name, val, unit in (
                ("LCP", round(base_lcp * jitter, 1), "ms"),
                ("INP", round(base_inp * jitter, 1), "ms"),
                ("CLS", round(base_cls * jitter, 3), "unitless"),
            ):
                v_ms = view_ms + seq * 120
                events.append(
                    {
                        "event_id": uuidv7(v_ms, f"{run_salt}:ev:{s_idx}:{seq}"),
                        "session_id": session_id,
                        "view_id": view_id,
                        "sequence": seq,
                        "client_time": ts_iso(v_ms),
                        "kind": "vital",
                        "vital": {
                            "name": vital_name,
                            "value": val,
                            "unit": unit,
                            "metric_id": f"{vital_name.lower()}-{s_idx}-{hop}",
                        },
                    }
                )
                seq += 1

            res_ms = view_ms + 900
            linked = sample_trace_ids[(s_idx + hop) % len(sample_trace_ids)] if sample_trace_ids else None
            failed_req = path == "/checkout" and s_idx % 4 == 0
            resource_obj: dict[str, Any] = {
                "initiator": "fetch",
                "method": method,
                "url": api_url,
                "status_code": 502 if failed_req else 200,
                "duration_ms": round(base_dur * jitter * (1.8 if failed_req else 1.0), 1),
                "outcome": "error" if failed_req else "ok",
            }
            if linked is not None:
                resource_obj["trace_id"] = linked[0]
                resource_obj["span_id"] = linked[1]
            events.append(
                {
                    "event_id": uuidv7(res_ms, f"{run_salt}:ev:{s_idx}:{seq}"),
                    "session_id": session_id,
                    "view_id": view_id,
                    "sequence": seq,
                    "client_time": ts_iso(res_ms),
                    "kind": "resource",
                    "resource": resource_obj,
                }
            )
            seq += 1

            if (path == "/checkout" and s_idx % 3 == 0) or (path == "/cart" and s_idx % 5 == 0):
                err_ms = view_ms + 1400
                is_type_err = path == "/checkout"
                events.append(
                    {
                        "event_id": uuidv7(err_ms, f"{run_salt}:ev:{s_idx}:{seq}"),
                        "session_id": session_id,
                        "view_id": view_id,
                        "sequence": seq,
                        "client_time": ts_iso(err_ms),
                        "kind": "error",
                        "error": {
                            "source": "error" if is_type_err else "unhandled_rejection",
                            "type": "TypeError" if is_type_err else "CheckoutError",
                            "message": (
                                "Cannot read properties of undefined (reading 'formattedTotal')"
                                if is_type_err
                                else "Cart summary quote expired before confirmation"
                            ),
                            "stack": (
                                "TypeError: Cannot read properties of undefined (reading 'formattedTotal')\n"
                                "    at renderSummary (https://storefront.wyrd.local/assets/checkout.js:142:28)\n"
                                "    at CheckoutTotals (https://storefront.wyrd.local/assets/checkout.js:88:12)"
                                if is_type_err
                                else "CheckoutError: Cart summary quote expired before confirmation\n"
                                "    at submitCart (https://storefront.wyrd.local/assets/cart.js:61:15)"
                            ),
                        },
                    }
                )
                seq += 1

        batch = {
            "batch_id": uuidv7(session_ms + 30_000, f"{run_salt}:batch:{s_idx}"),
            "release": "1.1.0",
            "environment": "production",
            "sample_rate": 0.25,
            "sdk": {"name": "@wyrd/rum-browser", "version": "0.4.2"},
            "events": events,
        }
        batch_req = urllib.request.Request(
            f"{base_url.rstrip('/')}/v1/tenants/dev/rum/applications/storefront/batches",
            data=json.dumps(batch, separators=(",", ":")).encode("utf-8"),
            method="POST",
            headers=auth_headers,
        )
        try:
            with urllib.request.urlopen(batch_req, timeout=15) as resp:
                _ = resp.read()
                total_events += len(events)
        except urllib.error.HTTPError as err:
            print(f"RUM batch {s_idx} failed ({err.code}): {err.read().decode('utf-8', 'replace')}", file=sys.stderr)
            break

    return total_events


def seed_saved_analytics(base_url: str, api_key: str) -> tuple[int, int, int]:
    """Idempotently seed realistic saved queries, charts, and dashboards for dev review."""
    try:
        token = exchange_access_token(base_url, api_key)
    except Exception as exc:
        print(f"Skipping saved analytics seed (token exchange failed): {exc}", file=sys.stderr)
        return (0, 0, 0)

    auth_headers = {
        "Content-Type": "application/json",
        "X-Wyrd-Access-Token": f"Bearer {token}",
    }

    existing_titles: set[tuple[str, str]] = set()
    existing_ids: dict[tuple[str, str], tuple[str, int]] = {}
    listed_kinds: set[str] = set()
    for kind in ("query", "chart", "dashboard"):
        cursor: str | None = None
        seen_cursors: set[str] = set()
        ok = True
        while True:
            params = f"kind={kind}&include_archived=true"
            if cursor:
                params += f"&after={urllib.parse.quote(cursor, safe='')}"
            req = urllib.request.Request(
                f"{base_url.rstrip('/')}/v1/tenants/dev/analytics/assets?{params}",
                method="GET",
                headers=auth_headers,
            )
            try:
                with urllib.request.urlopen(req, timeout=15) as resp:
                    data = json.loads(resp.read().decode("utf-8"))
                    for item in data.get("assets", []):
                        title = str(item.get("title", ""))
                        existing_titles.add((kind, title))
                        if item.get("id") and item.get("archived_at") is None:
                            existing_ids[(kind, title)] = (str(item["id"]), int(item.get("revision", 1)))
                    next_cursor = data.get("next_cursor")
                    if not next_cursor or next_cursor in seen_cursors:
                        break
                    seen_cursors.add(str(next_cursor))
                    cursor = str(next_cursor)
            except Exception as exc:
                print(f"Warning: could not list existing {kind} assets; skipping {kind} seeding: {exc}", file=sys.stderr)
                ok = False
                break
        if ok:
            listed_kinds.add(kind)

    def create_asset(payload: dict[str, Any]) -> str | None:
        kind = str(payload["definition"]["kind"])
        title = str(payload["title"])
        if kind not in listed_kinds or (kind, title) in existing_titles:
            return None
        req = urllib.request.Request(
            f"{base_url.rstrip('/')}/v1/tenants/dev/analytics/assets",
            data=json.dumps(payload, separators=(",", ":")).encode("utf-8"),
            method="POST",
            headers=auth_headers,
        )
        try:
            with urllib.request.urlopen(req, timeout=15) as resp:
                created = json.loads(resp.read().decode("utf-8"))
                existing_titles.add((kind, title))
                summary = created.get("summary", {})
                asset_id = str(summary.get("id") or created.get("id") or title)
                existing_ids[(kind, title)] = (asset_id, int(summary.get("revision", 1)))
                return asset_id
        except urllib.error.HTTPError as err:
            print(
                f"Failed to seed {kind} '{title}' ({err.code}): {err.read().decode('utf-8', 'replace')}",
                file=sys.stderr,
            )
            return None

    queries: list[dict[str, Any]] = [
        {
            "title": "Span latency by operation",
            "description": "P50, P95, P99 and max duration across service operations.",
            "association": {"service_family": {"name": "support-desk"}},
            "definition": {
                "kind": "query",
                "spec": {
                    "sql": (
                        "SELECT service_name, name AS operation, count(*) AS spans,\n"
                        "  count(*) FILTER (WHERE status_code = 2) AS errors,\n"
                        "  round(approx_percentile_cont(duration_nano, 0.50) / 1e6, 1) AS p50_ms,\n"
                        "  round(approx_percentile_cont(duration_nano, 0.95) / 1e6, 1) AS p95_ms,\n"
                        "  round(max(duration_nano) / 1e6, 1) AS max_ms\n"
                        "FROM bifrost.traces.spans\n"
                        "WHERE start_time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                        "  AND start_time_unix_nano < CAST($2 AS TIMESTAMP)\n"
                        "GROUP BY service_name, name\n"
                        "ORDER BY p95_ms DESC\n"
                        "LIMIT 50"
                    ),
                    "parameters": [
                        {"binding": "range_start"},
                        {"binding": "range_end"},
                    ],
                },
            },
        },
        {
            "title": "Support desk model token usage",
            "description": "Recent LLM spans with input and output token counts.",
            "association": {"service_family": {"name": "support-desk"}},
            "definition": {
                "kind": "query",
                "spec": {
                    "sql": (
                        "SELECT service_name, gen_ai_request_model,\n"
                        "  gen_ai_usage_input_tokens, gen_ai_usage_output_tokens,\n"
                        "  round(duration_nano / 1e6, 1) AS duration_ms,\n"
                        "  start_time_unix_nano\n"
                        "FROM bifrost.traces.spans\n"
                        "WHERE start_time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                        "  AND start_time_unix_nano < CAST($2 AS TIMESTAMP)\n"
                        "  AND gen_ai_request_model IS NOT NULL\n"
                        "ORDER BY start_time_unix_nano DESC\n"
                        "LIMIT 100"
                    ),
                    "parameters": [
                        {"binding": "range_start"},
                        {"binding": "range_end"},
                    ],
                },
            },
        },
        {
            "title": "Policy desk verification failures",
            "description": "Warning and error log records emitted across services.",
            "association": {"service_family": {"name": "policy-desk"}},
            "definition": {
                "kind": "query",
                "spec": {
                    "sql": (
                        "SELECT time_unix_nano, service_name, severity_text, body_text\n"
                        "FROM bifrost.logs.records\n"
                        "WHERE time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                        "  AND time_unix_nano < CAST($2 AS TIMESTAMP)\n"
                        "  AND severity_number >= 13\n"
                        "ORDER BY time_unix_nano DESC\n"
                        "LIMIT 100"
                    ),
                    "parameters": [
                        {"binding": "range_start"},
                        {"binding": "range_end"},
                    ],
                },
            },
        },
        {
            "title": "Slowest browser API requests",
            "description": "Top storefront browser API calls ranked by p75 duration.",
            "association": {"service_family": {"name": "support-desk"}},
            "definition": {
                "kind": "query",
                "spec": {
                    "sql": (
                        "SELECT name AS endpoint, method, count(*) AS requests,\n"
                        "  round(approx_percentile_cont(duration_ms, 0.75), 1) AS p75_ms\n"
                        "FROM bifrost.rum.events\n"
                        "WHERE kind = 'resource' AND duration_ms IS NOT NULL\n"
                        "  AND wyrd_ingested_at >= CAST($1 AS TIMESTAMP)\n"
                        "  AND wyrd_ingested_at < CAST($2 AS TIMESTAMP)\n"
                        "GROUP BY name, method\n"
                        "ORDER BY p75_ms DESC\n"
                        "LIMIT 25"
                    ),
                    "parameters": [
                        {"binding": "range_start"},
                        {"binding": "range_end"},
                    ],
                },
            },
        },
        {
            "title": "Service error breakdown",
            "description": "Total spans and error counts grouped by service.",
            "definition": {
                "kind": "query",
                "spec": {
                    "sql": (
                        "SELECT service_name, count(*) AS spans,\n"
                        "  count(*) FILTER (WHERE status_code = 2) AS errors\n"
                        "FROM bifrost.traces.spans\n"
                        "WHERE start_time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                        "  AND start_time_unix_nano < CAST($2 AS TIMESTAMP)\n"
                        "GROUP BY service_name\n"
                        "ORDER BY errors DESC, spans DESC"
                    ),
                    "parameters": [
                        {"binding": "range_start"},
                        {"binding": "range_end"},
                    ],
                },
            },
        },
    ]

    charts: list[dict[str, Any]] = [
        {
            "title": "Span volume over time",
            "description": "Five-minute trace throughput across services.",
            "association": {"service_family": {"name": "support-desk"}},
            "definition": {
                "kind": "chart",
                "spec": {
                    "query": {
                        "inline": {
                            "sql": (
                                "SELECT date_bin(INTERVAL '5 minutes', start_time_unix_nano, TIMESTAMP '1970-01-01 00:00:00Z') AS bucket,\n"
                                "  service_name, count(*) AS spans\n"
                                "FROM bifrost.traces.spans\n"
                                "WHERE start_time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                                "  AND start_time_unix_nano < CAST($2 AS TIMESTAMP)\n"
                                "GROUP BY bucket, service_name\n"
                                "ORDER BY bucket ASC"
                            ),
                            "parameters": [
                                {"binding": "range_start"},
                                {"binding": "range_end"},
                            ],
                        }
                    },
                    "unit": "spans",
                    "visualization": {
                        "type": "timeseries",
                        "x": "bucket",
                        "y": ["spans"],
                        "series": "service_name",
                    },
                },
            },
        },
        {
            "title": "P95 latency by service",
            "description": "95th percentile span latency per service.",
            "association": {"service_family": {"name": "support-desk"}},
            "definition": {
                "kind": "chart",
                "spec": {
                    "query": {
                        "inline": {
                            "sql": (
                                "SELECT service_name,\n"
                                "  round(approx_percentile_cont(duration_nano, 0.95) / 1e6, 1) AS p95_ms\n"
                                "FROM bifrost.traces.spans\n"
                                "WHERE start_time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                                "  AND start_time_unix_nano < CAST($2 AS TIMESTAMP)\n"
                                "GROUP BY service_name\n"
                                "ORDER BY p95_ms DESC"
                            ),
                            "parameters": [
                                {"binding": "range_start"},
                                {"binding": "range_end"},
                            ],
                        }
                    },
                    "unit": "ms",
                    "visualization": {
                        "type": "bar",
                        "x": "service_name",
                        "y": ["p95_ms"],
                    },
                },
            },
        },
        {
            "title": "Log volume by severity",
            "description": "Stacked log counts across severity levels.",
            "association": {"service_family": {"name": "policy-desk"}},
            "definition": {
                "kind": "chart",
                "spec": {
                    "query": {
                        "inline": {
                            "sql": (
                                "SELECT date_bin(INTERVAL '10 minutes', time_unix_nano, TIMESTAMP '1970-01-01 00:00:00Z') AS bucket,\n"
                                "  severity_text, count(*) AS logs\n"
                                "FROM bifrost.logs.records\n"
                                "WHERE time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                                "  AND time_unix_nano < CAST($2 AS TIMESTAMP)\n"
                                "GROUP BY bucket, severity_text\n"
                                "ORDER BY bucket ASC"
                            ),
                            "parameters": [
                                {"binding": "range_start"},
                                {"binding": "range_end"},
                            ],
                        }
                    },
                    "unit": "logs",
                    "visualization": {
                        "type": "timeseries",
                        "x": "bucket",
                        "y": ["logs"],
                        "series": "severity_text",
                        "mark": "bar",
                    },
                },
            },
        },
        {
            "title": "Storefront API latency (p75)",
            "description": "P75 resource duration across storefront browser API endpoints.",
            "association": {"service_family": {"name": "support-desk"}},
            "definition": {
                "kind": "chart",
                "spec": {
                    "query": {
                        "inline": {
                            "sql": (
                                "SELECT name AS endpoint,\n"
                                "  round(approx_percentile_cont(duration_ms, 0.75), 1) AS p75_ms\n"
                                "FROM bifrost.rum.events\n"
                                "WHERE kind = 'resource' AND duration_ms IS NOT NULL\n"
                                "  AND wyrd_ingested_at >= CAST($1 AS TIMESTAMP)\n"
                                "  AND wyrd_ingested_at < CAST($2 AS TIMESTAMP)\n"
                                "GROUP BY name\n"
                                "ORDER BY p75_ms DESC"
                            ),
                            "parameters": [
                                {"binding": "range_start"},
                                {"binding": "range_end"},
                            ],
                        }
                    },
                    "unit": "ms",
                    "visualization": {
                        "type": "bar",
                        "x": "endpoint",
                        "y": ["p75_ms"],
                    },
                },
            },
        },
        {
            "title": "Total spans in window",
            "description": "Single-stat span count across the selected window.",
            "definition": {
                "kind": "chart",
                "spec": {
                    "query": {
                        "inline": {
                            "sql": (
                                "SELECT count(*) AS total_spans\n"
                                "FROM bifrost.traces.spans\n"
                                "WHERE start_time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                                "  AND start_time_unix_nano < CAST($2 AS TIMESTAMP)"
                            ),
                            "parameters": [
                                {"binding": "range_start"},
                                {"binding": "range_end"},
                            ],
                        }
                    },
                    "unit": "spans",
                    "visualization": {
                        "type": "stat",
                        "y": "total_spans",
                    },
                },
            },
        },
        {
            "title": "Policy desk span latency",
            "description": "Median and P95 latency over time across services.",
            "association": {"service_family": {"name": "policy-desk"}},
            "definition": {
                "kind": "chart",
                "spec": {
                    "query": {
                        "inline": {
                            "sql": (
                                "SELECT date_bin(INTERVAL '5 minutes', start_time_unix_nano, TIMESTAMP '1970-01-01 00:00:00Z') AS bucket,\n"
                                "  round(approx_percentile_cont(duration_nano, 0.50) / 1e6, 1) AS p50_ms,\n"
                                "  round(approx_percentile_cont(duration_nano, 0.95) / 1e6, 1) AS p95_ms\n"
                                "FROM bifrost.traces.spans\n"
                                "WHERE start_time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                                "  AND start_time_unix_nano < CAST($2 AS TIMESTAMP)\n"
                                "GROUP BY bucket\n"
                                "ORDER BY bucket ASC"
                            ),
                            "parameters": [
                                {"binding": "range_start"},
                                {"binding": "range_end"},
                            ],
                        }
                    },
                    "unit": "ms",
                    "visualization": {
                        "type": "timeseries",
                        "x": "bucket",
                        "y": ["p50_ms", "p95_ms"],
                    },
                },
            },
        },
    ]

    q_created = sum(1 for item in queries if create_asset(item))
    c_created = sum(1 for item in charts if create_asset(item))

    dashboards: list[dict[str, Any]] = [
        {
            "title": "Support desk health",
            "description": "Span volume, error spans, tail latency, and slowest operations for support-desk.",
            "association": {"service_family": {"name": "support-desk"}},
            "definition": {
                "kind": "dashboard",
                "spec": {
                    "default_range": {"last": "6h"},
                    "variables": [],
                    "panels": [
                        {
                            "id": "requests",
                            "title": "Spans",
                            "layout": {"x": 0, "y": 0, "w": 4, "h": 3},
                            "chart": {
                                "inline": {
                                    "query": {
                                        "inline": {
                                            "sql": (
                                                "SELECT count(*) AS spans\n"
                                                "FROM bifrost.traces.spans\n"
                                                "WHERE service_name = 'support-desk'\n"
                                                "  AND start_time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                                                "  AND start_time_unix_nano < CAST($2 AS TIMESTAMP)"
                                            ),
                                            "parameters": [
                                                {"binding": "range_start"},
                                                {"binding": "range_end"},
                                            ],
                                        }
                                    },
                                    "unit": "spans",
                                    "visualization": {"type": "stat", "y": "spans"},
                                }
                            },
                        },
                        {
                            "id": "error_rate",
                            "title": "Error spans",
                            "layout": {"x": 4, "y": 0, "w": 4, "h": 3},
                            "chart": {
                                "inline": {
                                    "query": {
                                        "inline": {
                                            "sql": (
                                                "SELECT count(*) FILTER (WHERE status_code = 2) AS errors\n"
                                                "FROM bifrost.traces.spans\n"
                                                "WHERE service_name = 'support-desk'\n"
                                                "  AND start_time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                                                "  AND start_time_unix_nano < CAST($2 AS TIMESTAMP)"
                                            ),
                                            "parameters": [
                                                {"binding": "range_start"},
                                                {"binding": "range_end"},
                                            ],
                                        }
                                    },
                                    "unit": "errors",
                                    "visualization": {"type": "stat", "y": "errors"},
                                }
                            },
                        },
                        {
                            "id": "p95_latency",
                            "title": "p95 latency",
                            "layout": {"x": 8, "y": 0, "w": 4, "h": 3},
                            "chart": {
                                "inline": {
                                    "query": {
                                        "inline": {
                                            "sql": (
                                                "SELECT round(approx_percentile_cont(duration_nano, 0.95) / 1e6, 1) AS p95_ms\n"
                                                "FROM bifrost.traces.spans\n"
                                                "WHERE service_name = 'support-desk'\n"
                                                "  AND start_time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                                                "  AND start_time_unix_nano < CAST($2 AS TIMESTAMP)"
                                            ),
                                            "parameters": [
                                                {"binding": "range_start"},
                                                {"binding": "range_end"},
                                            ],
                                        }
                                    },
                                    "unit": "ms",
                                    "visualization": {"type": "stat", "y": "p95_ms"},
                                }
                            },
                        },
                        {
                            "id": "request_latency",
                            "title": "Span latency",
                            "layout": {"x": 0, "y": 3, "w": 7, "h": 5},
                            "chart": {
                                "inline": {
                                    "query": {
                                        "inline": {
                                            "sql": (
                                                "SELECT date_bin(INTERVAL '10 minutes', start_time_unix_nano, TIMESTAMP '1970-01-01 00:00:00Z') AS bucket,\n"
                                                "  round(approx_percentile_cont(duration_nano, 0.95) / 1e6, 1) AS p95,\n"
                                                "  round(approx_percentile_cont(duration_nano, 0.50) / 1e6, 1) AS p50\n"
                                                "FROM bifrost.traces.spans\n"
                                                "WHERE service_name = 'support-desk'\n"
                                                "  AND start_time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                                                "  AND start_time_unix_nano < CAST($2 AS TIMESTAMP)\n"
                                                "GROUP BY bucket\n"
                                                "ORDER BY bucket ASC"
                                            ),
                                            "parameters": [
                                                {"binding": "range_start"},
                                                {"binding": "range_end"},
                                            ],
                                        }
                                    },
                                    "unit": "ms",
                                    "visualization": {"type": "timeseries", "x": "bucket", "y": ["p95", "p50"]},
                                }
                            },
                        },
                        {
                            "id": "request_volume",
                            "title": "Span volume",
                            "layout": {"x": 7, "y": 3, "w": 5, "h": 5},
                            "chart": {
                                "inline": {
                                    "query": {
                                        "inline": {
                                            "sql": (
                                                "SELECT date_bin(INTERVAL '10 minutes', start_time_unix_nano, TIMESTAMP '1970-01-01 00:00:00Z') AS bucket,\n"
                                                "  count(*) AS volume\n"
                                                "FROM bifrost.traces.spans\n"
                                                "WHERE service_name = 'support-desk'\n"
                                                "  AND start_time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                                                "  AND start_time_unix_nano < CAST($2 AS TIMESTAMP)\n"
                                                "GROUP BY bucket\n"
                                                "ORDER BY bucket ASC"
                                            ),
                                            "parameters": [
                                                {"binding": "range_start"},
                                                {"binding": "range_end"},
                                            ],
                                        }
                                    },
                                    "unit": "spans",
                                    "visualization": {"type": "timeseries", "x": "bucket", "y": ["volume"], "mark": "bar"},
                                }
                            },
                        },
                        {
                            "id": "slowest_ops",
                            "title": "Slowest operations",
                            "layout": {"x": 0, "y": 8, "w": 7, "h": 5},
                            "chart": {
                                "inline": {
                                    "query": {
                                        "inline": {
                                            "sql": (
                                                "SELECT name AS operation, count(*) AS spans,\n"
                                                "  count(*) FILTER (WHERE status_code = 2) AS errors,\n"
                                                "  round(approx_percentile_cont(duration_nano, 0.95) / 1e6, 1) AS p95_ms\n"
                                                "FROM bifrost.traces.spans\n"
                                                "WHERE service_name = 'support-desk'\n"
                                                "  AND start_time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                                                "  AND start_time_unix_nano < CAST($2 AS TIMESTAMP)\n"
                                                "GROUP BY name\n"
                                                "ORDER BY p95_ms DESC\n"
                                                "LIMIT 8"
                                            ),
                                            "parameters": [
                                                {"binding": "range_start"},
                                                {"binding": "range_end"},
                                            ],
                                        }
                                    },
                                    "visualization": {"type": "table"},
                                }
                            },
                        },
                        {
                            "id": "failed_requests",
                            "title": "Error spans over time",
                            "layout": {"x": 7, "y": 8, "w": 5, "h": 5},
                            "chart": {
                                "inline": {
                                    "query": {
                                        "inline": {
                                            "sql": (
                                                "SELECT date_bin(INTERVAL '10 minutes', start_time_unix_nano, TIMESTAMP '1970-01-01 00:00:00Z') AS bucket,\n"
                                                "  count(*) FILTER (WHERE status_code = 2) AS errors\n"
                                                "FROM bifrost.traces.spans\n"
                                                "WHERE service_name = 'support-desk'\n"
                                                "  AND start_time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                                                "  AND start_time_unix_nano < CAST($2 AS TIMESTAMP)\n"
                                                "GROUP BY bucket\n"
                                                "ORDER BY bucket ASC"
                                            ),
                                            "parameters": [
                                                {"binding": "range_start"},
                                                {"binding": "range_end"},
                                            ],
                                        }
                                    },
                                    "unit": "errors",
                                    "visualization": {"type": "timeseries", "x": "bucket", "y": ["errors"]},
                                }
                            },
                        },
                    ],
                },
            },
        },
        {
            "title": "Policy desk overview",
            "description": "Log severity trends and service latency distribution.",
            "association": {"service_family": {"name": "policy-desk"}},
            "definition": {
                "kind": "dashboard",
                "spec": {
                    "default_range": {"last": "6h"},
                    "variables": [],
                    "panels": [
                        {
                            "id": "log_volume",
                            "title": "Log volume by severity",
                            "layout": {"x": 0, "y": 0, "w": 7, "h": 5},
                            "chart": {
                                "inline": {
                                    "query": {
                                        "inline": {
                                            "sql": (
                                                "SELECT date_bin(INTERVAL '15 minutes', time_unix_nano, TIMESTAMP '1970-01-01 00:00:00Z') AS bucket,\n"
                                                "  severity_text, count(*) AS logs\n"
                                                "FROM bifrost.logs.records\n"
                                                "WHERE time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                                                "  AND time_unix_nano < CAST($2 AS TIMESTAMP)\n"
                                                "GROUP BY bucket, severity_text\n"
                                                "ORDER BY bucket ASC"
                                            ),
                                            "parameters": [
                                                {"binding": "range_start"},
                                                {"binding": "range_end"},
                                            ],
                                        }
                                    },
                                    "unit": "logs",
                                    "visualization": {
                                        "type": "timeseries",
                                        "x": "bucket",
                                        "y": ["logs"],
                                        "series": "severity_text",
                                        "mark": "bar",
                                    },
                                }
                            },
                        },
                        {
                            "id": "p95_by_service",
                            "title": "P95 latency by service",
                            "layout": {"x": 7, "y": 0, "w": 5, "h": 5},
                            "chart": {
                                "inline": {
                                    "query": {
                                        "inline": {
                                            "sql": (
                                                "SELECT service_name,\n"
                                                "  round(approx_percentile_cont(duration_nano, 0.95) / 1e6, 1) AS p95_ms\n"
                                                "FROM bifrost.traces.spans\n"
                                                "WHERE start_time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                                                "  AND start_time_unix_nano < CAST($2 AS TIMESTAMP)\n"
                                                "GROUP BY service_name\n"
                                                "ORDER BY p95_ms DESC"
                                            ),
                                            "parameters": [
                                                {"binding": "range_start"},
                                                {"binding": "range_end"},
                                            ],
                                        }
                                    },
                                    "unit": "ms",
                                    "visualization": {"type": "bar", "x": "service_name", "y": ["p95_ms"]},
                                }
                            },
                        },
                    ],
                },
            },
        },
        {
            "title": "Browser storefront performance",
            "description": "Storefront API latency and slow endpoints across sessions.",
            "definition": {
                "kind": "dashboard",
                "spec": {
                    "default_range": {"last": "6h"},
                    "variables": [],
                    "panels": [
                        {
                            "id": "rum_api_p75",
                            "title": "Storefront API latency (p75)",
                            "layout": {"x": 0, "y": 0, "w": 6, "h": 5},
                            "chart": {
                                "inline": {
                                    "query": {
                                        "inline": {
                                            "sql": (
                                                "SELECT name AS endpoint,\n"
                                                "  round(approx_percentile_cont(duration_ms, 0.75), 1) AS p75_ms\n"
                                                "FROM bifrost.rum.events\n"
                                                "WHERE kind = 'resource' AND duration_ms IS NOT NULL\n"
                                                "  AND wyrd_ingested_at >= CAST($1 AS TIMESTAMP)\n"
                                                "  AND wyrd_ingested_at < CAST($2 AS TIMESTAMP)\n"
                                                "GROUP BY name\n"
                                                "ORDER BY p75_ms DESC"
                                            ),
                                            "parameters": [
                                                {"binding": "range_start"},
                                                {"binding": "range_end"},
                                            ],
                                        }
                                    },
                                    "unit": "ms",
                                    "visualization": {"type": "bar", "x": "endpoint", "y": ["p75_ms"]},
                                }
                            },
                        },
                        {
                            "id": "rum_endpoints",
                            "title": "Slowest browser API requests",
                            "layout": {"x": 6, "y": 0, "w": 6, "h": 5},
                            "chart": {
                                "inline": {
                                    "query": {
                                        "inline": {
                                            "sql": (
                                                "SELECT name AS endpoint, method, count(*) AS requests,\n"
                                                "  round(approx_percentile_cont(duration_ms, 0.75), 1) AS p75_ms\n"
                                                "FROM bifrost.rum.events\n"
                                                "WHERE kind = 'resource' AND duration_ms IS NOT NULL\n"
                                                "  AND wyrd_ingested_at >= CAST($1 AS TIMESTAMP)\n"
                                                "  AND wyrd_ingested_at < CAST($2 AS TIMESTAMP)\n"
                                                "GROUP BY name, method\n"
                                                "ORDER BY p75_ms DESC\n"
                                                "LIMIT 10"
                                            ),
                                            "parameters": [
                                                {"binding": "range_start"},
                                                {"binding": "range_end"},
                                            ],
                                        }
                                    },
                                    "visualization": {"type": "table"},
                                }
                            },
                        },
                    ],
                },
            },
        },
    ]

    pinned_span_vol = existing_ids.get(("chart", "Span volume over time"))
    if pinned_span_vol is not None:
        dashboards.append(
            {
                "title": "Service traffic (pinned charts)",
                "description": "Demonstrates pinned saved-chart revisions alongside inline panels.",
                "association": {"service_family": {"name": "support-desk"}},
                "definition": {
                    "kind": "dashboard",
                    "spec": {
                        "default_range": {"last": "6h"},
                        "variables": [],
                        "panels": [
                            {
                                "id": "pinned_volume",
                                "title": "Span volume over time",
                                "layout": {"x": 0, "y": 0, "w": 8, "h": 5},
                                "chart": {"saved": {"id": pinned_span_vol[0], "revision": pinned_span_vol[1]}},
                            },
                            {
                                "id": "active_services",
                                "title": "Active services",
                                "layout": {"x": 8, "y": 0, "w": 4, "h": 5},
                                "chart": {
                                    "inline": {
                                        "query": {
                                            "inline": {
                                                "sql": (
                                                    "SELECT count(DISTINCT service_name) AS services\n"
                                                    "FROM bifrost.traces.spans\n"
                                                    "WHERE start_time_unix_nano >= CAST($1 AS TIMESTAMP)\n"
                                                    "  AND start_time_unix_nano < CAST($2 AS TIMESTAMP)"
                                                ),
                                                "parameters": [
                                                    {"binding": "range_start"},
                                                    {"binding": "range_end"},
                                                ],
                                            }
                                        },
                                        "unit": "services",
                                        "visualization": {"type": "stat", "y": "services"},
                                    }
                                },
                            },
                        ],
                    },
                },
            }
        )

    d_created = sum(1 for item in dashboards if create_asset(item))
    return (q_created, c_created, d_created)


def main() -> int:
    parser = argparse.ArgumentParser(description="Seed multi-hour OTLP traces, logs, metrics, and RUM into dev:full.")
    parser.add_argument("--hours", type=float, default=6.0, help="Lookback window in hours (default: 6)")
    parser.add_argument("--buckets", type=int, default=36, help="Number of time buckets across the window (default: 36)")
    parser.add_argument("--only-analytics", action="store_true", help="Only seed saved queries and charts")
    parser.add_argument(
        "--server",
        default=os.environ.get("WYRD_PUBLIC_URL", "http://127.0.0.1:8080"),
        help="Running wyrd-server base URL (default: http://127.0.0.1:8080)",
    )
    args = parser.parse_args()

    api_key = load_api_key()
    if args.only_analytics:
        q_c, c_c, d_c = seed_saved_analytics(args.server, api_key)
        print(f"Seeded saved analytics into {args.server}: {q_c} queries, {c_c} charts, {d_c} dashboards.")
        return 0
    now_ns = int(time.time() * 1_000_000_000)
    window_ns = int(args.hours * 3600 * 1_000_000_000)
    step_ns = window_ns // args.buckets
    start_window_ns = now_ns - window_ns
    run_salt = str(int(time.time()))

    total_spans = 0
    total_logs = 0
    total_metrics = 0
    sample_trace_ids: list[tuple[str, str]] = []

    for i in range(args.buckets):
        bucket_start = start_window_ns + i * step_ns
        traces_payload, logs_payload, metrics_payload, s, l, m = build_bucket(
            i, args.buckets, bucket_start, step_ns, run_salt
        )
        for rs in traces_payload.get("resourceSpans", []):
            for ss in rs.get("scopeSpans", []):
                for sp in ss.get("spans", []):
                    if not sp.get("parentSpanId") and len(sample_trace_ids) < 24:
                        sample_trace_ids.append((sp["traceId"], sp["spanId"]))
        post_otlp(args.server, "/v1/traces", api_key, traces_payload)
        post_otlp(args.server, "/v1/logs", api_key, logs_payload)
        post_otlp(args.server, "/v1/metrics", api_key, metrics_payload)
        total_spans += s
        total_logs += l
        total_metrics += m

    total_rum = seed_rum(args.server, api_key, run_salt, sample_trace_ids)
    q_c, c_c, d_c = seed_saved_analytics(args.server, api_key)
    print(
        f"Seeded {args.buckets} buckets over {args.hours:g}h into {args.server}: "
        f"{total_spans} spans, {total_logs} logs, {total_metrics} metric points, {total_rum} RUM events, "
        f"{q_c} saved queries, {c_c} saved charts, {d_c} dashboards."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
