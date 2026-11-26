"""Type fixture pinning the browser RUM wire shapes ``wyrd.rum`` sends and returns.

`ty` checks this module in the `py:typecheck` lane with unused suppressions as
errors, so every valid shape below must type-check and every ``ty: ignore``
marks a shape the stubs must reject. It sits outside pytest collection.
"""

from __future__ import annotations

from typing import assert_type

from wyrd.rum import (
    Rum,
    RumBatch,
    RumEvent,
    RumMappingStatus,
    RumRange,
    RumResolvedFrame,
    RumSourceArtifactIdentity,
    RumStackFrame,
    RumVitalUnit,
)


def valid_inputs_and_typed_reads(rum: Rum) -> tuple[object, ...]:
    batch: RumBatch = {
        "batch_id": "0193",
        "release": "1.0.0",
        "environment": "production",
        "sample_rate": 1.0,
        "sdk": {"name": "wyrd-ai/browser", "version": "0.4.2"},
        "events": [
            {
                "event_id": "e1",
                "session_id": "s1",
                "sequence": 1,
                "client_time": "2026-11-26T00:00:00Z",
                "kind": "view",
                "view": {
                    "name": "/cart",
                    "loading_type": "initial",
                    "vital_support": {"lcp": True, "inp": True, "cls": False},
                },
            },
            {
                "event_id": "e2",
                "session_id": "s1",
                "view_id": "e1",
                "sequence": 2,
                "client_time": "2026-11-26T00:00:01Z",
                "kind": "resource",
                "resource": {
                    "initiator": "xhr",
                    "method": "GET",
                    "url": "https://shop.example/api",
                    "duration_ms": 12.5,
                    "outcome": "aborted",
                },
            },
        ],
    }
    window: RumRange = {"from": "2026-11-26T00:00:00Z", "to": "2026-11-26T01:00:00Z"}
    by_path: RumSourceArtifactIdentity = {"release": "1.0.0", "minified_path": "/assets/app.js"}
    receipt = rum.ingest("shop", batch)
    detail = rum.error("shop", "e3", window)
    status = detail["mapping"]["status"]
    assert_type(status, RumMappingStatus)
    frames = detail["mapping"].get("frames")
    assert_type(frames, list[RumResolvedFrame] | None)
    original = frames[0].get("original") if frames else None
    assert_type(original, RumStackFrame | None)
    event = detail["event"]["event"]
    assert_type(event, RumEvent)
    message = event["error"]["message"] if event["kind"] == "error" else None
    vital = rum.performance("shop", window)["vitals"][0]
    assert_type(vital["unit"], RumVitalUnit)
    assert_type(vital.get("p75"), float | None)
    first = rum.sessions("shop", window)["sessions"][0]["session_id"]
    group = rum.errors("shop", window)["groups"][0]["latest_event_id"]
    timeline = rum.session("shop", first, window)["events"]
    artifact = rum.upload_source("shop", by_path, b"{}")
    return (receipt["accepted"], message, group, timeline, artifact["sha256"])


def missing_and_invalid_fixed_fields_are_rejected(rum: Rum) -> tuple[object, ...]:
    no_release: RumSourceArtifactIdentity = {"minified_path": "/assets/app.js"}  # ty: ignore[missing-typed-dict-key]
    unknown_kind: RumEvent = {  # ty: ignore[invalid-assignment]
        "event_id": "e1",
        "session_id": "s1",
        "sequence": 1,
        "client_time": "2026-11-26T00:00:00Z",
        "kind": "click",
        "action": {"name": "buy"},
    }
    outcome: RumEvent = {  # ty: ignore[invalid-assignment]
        "event_id": "e2",
        "session_id": "s1",
        "sequence": 2,
        "client_time": "2026-11-26T00:00:00Z",
        "kind": "resource",
        "resource": {
            "initiator": "xhr",
            "method": "GET",
            "url": "https://shop.example/api",
            "duration_ms": 1.0,
            "outcome": "timeout",
        },
    }
    window: RumRange = {"from": "2026-11-26T00:00:00Z", "to": "2026-11-26T01:00:00Z"}
    first = rum.error("shop", "e3", window)["mapping"].get("frames")[0]  # ty: ignore[not-subscriptable]
    return (no_release, unknown_kind, outcome, first)
