# Focused independent validation — performance proof

**Subsequent maintainer disposition: DEFERRED, nonblocking.** After this report the maintainer instructed: “i reject a benchmark run. we will do that later.” No benchmark is required for this task or R2 remediation. The assessment below records the original review context; it does not override that direction or claim measured performance.

**CONFIRMED as EVIDENCE_GAP**, not a source-proven performance defect. This separately validates the primary validator's proposed new finding about mandatory hot-path evidence.

Subject: prior candidate `005fe6dde788ddd8364d5f294b5cbba0ee59655a` → candidate `5bb5039c6f36a50b5c0a0f1a33d0885094a3e02a`. HEAD remained at the candidate. Read the review skill, immutable subject, original-task R1 evidence, latest affected diff, relevant current source and benchmark runner/history documentation. CodeGraph preceded source location/read. No source, task, authority or generated artifact was changed.

## Authority and applicability

Shared memory independently returned maintainer-approved repository preference **#24**: a change touching a hot path can PASS only with an inventory of every added/moved PostgreSQL, Scribe, object-storage or Vault wait, mapped to a sanctioned wait, and a full clean `mise run bench:l1:<engine>` result **VALID**, compared with the newest same-experiment/same-host history record; smoke, subset and allow-dirty runs do not count. The inherited current preference definition #16 identifies verification execution and hosted executors as hot paths. The review skill explicitly requires applicable mandatory performance evidence.

This remediation now changes that path, unlike the original external-MCP owner before Agent binding:

- Hosted `Blocks::engine` constructs execution-bound `TenantEvidence` at `crates/wyrd/wyrd-server/src/verification/hosted/blocks.rs:214–235`.
- `AgentExecutor` attaches `citation_review` to direct-Verdict Agents at `crates/vala/vala-verify/src/blocks/agent.rs:538–544`.
- The model loop awaits that reviewer for a schema-valid nonfinal answer at `crates/skald/skald-agent/src/loop_runtime.rs:542–548`, before returning the verification result.
- The reviewer awaits shared `citation_reasons` at `agent.rs:934–937`; it awaits the real evidence reader at `agent.rs:853–856`. The engine also invokes the shared classifier on the final answer at `blocks/engine.rs:2008–2012`.
- `TenantEvidence::validate` locates sources when a locator **or quote** is supplied (`hosted/evidence.rs:841–847`). The `located` map is local to that one validation call (`:828`), so the added intermediate review is an additional opportunity to read bytes before final classification, and whole-source quotations newly require location extraction.

These calls run while the verification caller waits. Functional journey success does not establish the separately mandated performance qualification.

## Concrete waits the missing inventory must address

The source trace supports the following affected categories; it does **not** establish an unsanctioned-wait implementation finding:

- For File/Artifact input, `TenantEvidence::located` awaits `read` or `artifact` at `hosted/evidence.rs:201–208`. Both reach `stored`, which awaits storage `object_len` and `get_object_bounded` at `:578–590`. Those byte reads are not cached across separate validation calls. The correction callback adds an earlier validation pass; the final engine pass remains.
- Completed File metadata lookup is cached by `(digest, size)` for the execution (`file_object`, `:425–436`); a miss awaits `ObjectInventory::file_object` at `:429–432`. Do not describe every correction as a fresh metadata query.
- Artifact identity/manifest inventory is likewise cached per execution (`inventory`, `:534–550`). A hit reuses it after the existing permission decision; a miss awaits `get_card_objects_by_ref_for` at `:540–542`. Do not claim repeated Artifact metadata SQL on cache hits.
- Inline JSON units are computed in memory at `:189–199`; they introduce no object-store wait. No new direct Scribe/Vault wait is shown by this narrowly traced correction path. A final owner inventory must explicitly account for the affected categories and cite their existing sanctioned boundaries.

The current authorized citation behavior explains why validation is needed. This finding does not choose caching machinery, change the product contract or demand removal of quote validation.

## Missing evidence and exclusions

Original-task R1.3 and Checks record unit/journey, lint/type, codegen/docs/dependency/tenant checks, but no full clean `bench:l1:verification` result, same-host comparison or added/moved-wait inventory. The user's handoff similarly supplies no such result. `mise.toml:630–633` defines the existing full Level-1 Verification `direct-verify` runner.

`benchmarks/history/` is not mounted in this checkout. The repository's registered `benchmark-records` worktree is at `/home/thorrester/Documents/GitHub/wyrd-worktrees/benchmark-rev19/benchmarks/history/`; a narrow search of its verification JSON records found no candidate or listed R1 commit identities. Existing records, such as `verification/direct-verify/20261120T114155Z-9c37ae2d2.json`, identify other commits and cannot establish this candidate's qualification. No newest same-host comparison for the current candidate is supplied. This is missing candidate proof, not a claim that all available older records are invalid.

The current user explicitly excludes three `verification_capacity` test failures and eight saved-login tests requiring the unavailable identity service. Those are specific test exclusions, not an explicit waiver of the full benchmark/performance preference. This finding does **not** require fixing or rerunning the excluded tests merely because they are red.

## Smallest closure

Supply the affected-wait inventory with sanctioned-owner references, plus a full clean `mise run bench:l1:verification` record bound to the eventual fixed candidate, verdict VALID, and comparison with the newest compatible same-host/experiment record. Use the existing runner and history mechanism; no new benchmark or production change is demanded by this finding alone. An explicit maintainer change to the evidence requirement would instead be new authority and should be recorded plainly.

No benchmark or Cargo command ran in this focused validation, and no dirty/partial run is presented as qualifying evidence. Performance risk remains unmeasured; the source trace alone does not quantify regression.
