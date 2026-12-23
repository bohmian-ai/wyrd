---
id: TASK-011
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-10]
depends_on: []
---

# Reuse compatible Jev deployments without sharing call history

Follow the [five Python groups](../../../initiatives/test-gate-runtime/research/language-journeys.md#python-gateway-and-verification-21-starts-to-five). In `sdks/wyrd-sdk-python/tests/integration/test_gateway_jev.py` reuse the existing `jev` setup and teardown for a scoped receiver and server. Keep function isolation for incompatible cases. Preserve the pytest entry points and every parameter ID in the integration and gateway lanes.

## Acceptance

1. **Python caller evaluates policy decisions (REQ-10).** Begin with the eight compatible policy desk cases. Keep the original declaration, start a fresh Run per call and take the delivery offset before each action. Assert exact threshold, choice, probability, score, malformed-answer reasons, unaffected checks and four deliveries per malformed input. Inject an unexpected delivery within the observation window to establish probe sensitivity. Do not reset counters or hide traffic.
2. **Caller sends native and OpenAI requests or combines answers (REQ-10).** Exercise the remaining four groups separately. Compare original headers, credentials, bodies, usage and zero delivery on local refusal. Keep typed and dictionary inputs, question order, breakdowns, reasons, exact one or two calls as applicable and the selected answers. Isolate conflicting Card definitions even when names match. Preserve separate deployments for cooldown, history-sensitive or gateway-health changes.
3. **Maintainer reruns the same outcomes (REQ-10).** Compare individual, grouped and reordered pytest selections. Force failure while a receiver is active and check environment restoration, client and listener shutdown and temporary resource cleanup. Compare equivalent isolated and grouped lane durations including setup and teardown and count actual starts against 21 → 5. Retain isolation if sharing changes outcomes, detection or makes the lane slower.

Use `mise run py:test:integration` and `mise run test:gateway:journey` for real service setup and consumers. Keep top-level tests, run `mise run py:format:check`, `mise run py:lints` and `mise run py:typecheck`. Keep testing support outside the production wheel.
