"""Type fixture pinning the browser RUM wire shapes ``wyrd.rum`` sends and returns.

`ty` checks this module in the `py:typecheck` lane with unused suppressions as
errors, so every valid shape below must type-check and every ``ty: ignore``
marks a shape the stubs must reject. It sits outside pytest collection.
"""

from __future__ import annotations

from wyrd.rum import (
    Rum,
    RumBatch,
    RumEvent,
    RumSourceArtifactIdentity,
)


def valid_inputs_and_typed_results(rum: Rum) -> tuple[object, ...]:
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
    by_path: RumSourceArtifactIdentity = {"release": "1.0.0", "minified_path": "/assets/app.js"}
    receipt = rum.ingest("shop", batch)
    artifact = rum.upload_source("shop", by_path, b"{}")
    return (receipt["accepted"], artifact["sha256"])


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
    removed = rum.error("shop", "e3", {"from": "2026-11-26T00:00:00Z"})  # ty: ignore[unresolved-attribute]
    return (no_release, unknown_kind, outcome, removed)
