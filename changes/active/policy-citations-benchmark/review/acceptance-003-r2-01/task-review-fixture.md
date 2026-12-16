# TASK-003 independent fixture check

**Confirmed.** `TESTING.md:341–351` requires checked-in Cards under `fixtures/cards/<story>/` for every client-facing SDK test and expressly forbids editing or building YAML in test code. TASK-003:29–30 selects this Python SDK journey. The Python SDK AGENTS Tests section and approved spec revision 2 (R8) provide no exception. The task prescribes observable results and leaves fixture setup open.

In `sdks/wyrd-sdk-python/tests/integration/test_verifier_building_blocks.py:2135–2145`, the test rewrites a Verifier name, appends both options, constructs Service YAML and declares those temporary Cards. Check in the passage Verifier and Service beside the existing judge in `fixtures/cards/artifact_workspaces/`. Keep the generated PDF marker and the immediate and retained assertions.

Static review of HEAD `f7aedde3cfc531952a18438f234c5457324bf602` with binary diff SHA-256 `58face3aa1707917e78fa3f576ab17055673c1c30e8a548343b0fad01d37ae39`. No runtime test was needed to establish how the YAML is authored.
