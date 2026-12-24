#!/usr/bin/env python3
"""Seed realistic multi-hour OTLP traces, logs, and metrics into a running dev:full server.

Sends one small OTLP/HTTP JSON batch per time bucket across the configured lookback
window (default 6 hours, 36 ten-minute buckets) so every batch stays within one
Bifrost time partition and every chart, sparkline, and explorer view renders a rich
multi-hour time series without restarting dev:full.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import pathlib
import sys
import time
import tomllib
import urllib.error
import urllib.request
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

        point_ts = str(bucket_start_ns + step_ns // 2)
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
                                    "dataPoints": [
                                        {
                                            "startTimeUnixNano": str(bucket_start_ns),
                                            "timeUnixNano": point_ts,
                                            "count": str(len(durations_ms)),
                                            "sum": round(sum(durations_ms), 2),
                                            "min": round(min(durations_ms), 2),
                                            "max": round(max(durations_ms), 2),
                                            "explicitBounds": bounds,
                                            "bucketCounts": [str(c) for c in counts],
                                            "attributes": [str_attr("http.route", svc["route"].split(" ", 1)[1])],
                                        }
                                    ],
                                },
                            },
                            {
                                "name": "gen_ai.client.token.usage",
                                "unit": "{token}",
                                "sum": {
                                    "aggregationTemporality": 1,
                                    "isMonotonic": True,
                                    "dataPoints": [
                                        {
                                            "startTimeUnixNano": str(bucket_start_ns),
                                            "timeUnixNano": point_ts,
                                            "asInt": str(total_tokens),
                                            "attributes": [str_attr("gen_ai.request.model", svc["model"])],
                                        }
                                    ],
                                },
                            },
                            {
                                "name": "wyrd.queue.depth",
                                "unit": "1",
                                "gauge": {
                                    "dataPoints": [
                                        {
                                            "timeUnixNano": point_ts,
                                            "asDouble": round(4.0 + 18.0 * incident + (bucket_idx + s_idx) % 7, 1),
                                        }
                                    ]
                                },
                            },
                        ],
                    }
                ],
            }
        )
        metric_count += 3

    return (
        {"resourceSpans": resource_spans},
        {"resourceLogs": resource_logs},
        {"resourceMetrics": resource_metrics},
        span_count,
        log_count,
        metric_count,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description="Seed multi-hour OTLP traces, logs, and metrics into dev:full.")
    parser.add_argument("--hours", type=float, default=6.0, help="Lookback window in hours (default: 6)")
    parser.add_argument("--buckets", type=int, default=36, help="Number of time buckets across the window (default: 36)")
    parser.add_argument(
        "--server",
        default=os.environ.get("WYRD_PUBLIC_URL", "http://127.0.0.1:8080"),
        help="Running wyrd-server base URL (default: http://127.0.0.1:8080)",
    )
    args = parser.parse_args()

    api_key = load_api_key()
    now_ns = int(time.time() * 1_000_000_000)
    window_ns = int(args.hours * 3600 * 1_000_000_000)
    step_ns = window_ns // args.buckets
    start_window_ns = now_ns - window_ns
    run_salt = str(int(time.time()))

    total_spans = 0
    total_logs = 0
    total_metrics = 0

    for i in range(args.buckets):
        bucket_start = start_window_ns + i * step_ns
        traces_payload, logs_payload, metrics_payload, s, l, m = build_bucket(
            i, args.buckets, bucket_start, step_ns, run_salt
        )
        post_otlp(args.server, "/v1/traces", api_key, traces_payload)
        post_otlp(args.server, "/v1/logs", api_key, logs_payload)
        post_otlp(args.server, "/v1/metrics", api_key, metrics_payload)
        total_spans += s
        total_logs += l
        total_metrics += m

    print(
        f"Seeded {args.buckets} buckets over {args.hours:g}h into {args.server}: "
        f"{total_spans} spans, {total_logs} logs, {total_metrics} metric points."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
