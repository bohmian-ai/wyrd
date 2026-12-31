# Gateway provider expansion review

## Task readiness · 2026-12-31

**READY** for [approved revision 1](spec.md) at base `8f60b34b75`.
Independent Claude Code `claude-opus-5-6`, medium effort, read-only
[task review](../../../.agents/skills/wyrd-task-review/SKILL.md) of the working packet.

- **Charter compliance PASS** for TASK-001 through TASK-012.
- **Delivery readiness PASS** for the combined seven-phase plan.
  [Rollout order](tasks/TASK-001-streamed-tools.md#shared-delivery-rules)
  and direct implementation dependencies remain distinct.
- No open planning findings. All tasks remain proposed.

The planner checked each charter, inherited proof and verification scope.
The independent spec-and-task reader identified gaps in tool choice,
per-channel signed replay, provider setup and phase ordering. The planner
corrected those and rechecked all consumers of the shared rules.

A fresh review under the revised skills blocked on exact-model coverage
and the missing two-build cutover runner. TASK-003 now owns that lane
for TASK-003 through TASK-006. The planner also clarified the discovery
client and public HTTPS gate. Re-review covered all twelve tasks and
left only TASK-008 open. The final review verified the corrected schema,
image and reasoning cases against the [qualification rows](design/qualification.md)
and reused the eleven unchanged passes.

SHA-256 of the reviewed spec and concatenated task files in ID order

- Spec `c6efdea8dd516589a04a3f6ef9fb70e48b1372f12a5fd6711e620b731deecfe4`
- Tasks `20404fa71c2605a4672963372024528b9fb4ba2fcbd960153114f04eb5ea38cb`

Static planning evidence only. The cutover and coding-client lanes remain
to be built. Implementation baselines, candidate reviews, CI, integrated
journeys and live qualification remain open. No delivery or activation
is authorized by this verdict.

## TASK-001 · 2026-12-31 (Final PASS)

**PASS** at candidate `462a3a52b9249da49705cfac7a3c023055c1c7d5` (tested code `620fad39a0f07d09c80b5d5c67618ec66ed1b73d`) and merge-integration commit `cb5b17fffb10ad994dd665fc7e7e6cc7c6e96be9` (with `origin/main` `09caa89e43` / PR #364 TASK-010).
Independent Codex `gpt-6.3-astra`, medium effort, read-only `$wyrd-task-review` (with Astra 6.3 `high` `$5why` root-cause audit closing F1 into a single canonical borrowed validator in `protocols/openai/chat.rs`).

- **All findings closed:** F1 (single canonical borrowed `chat::history` validator, zero malformed-history escape to native fallback, strict object/role/content/refusal/argument/pairing checks), F2 (Anthropic stream block lifecycle in `protocols/anthropic/stream.rs`), F3 (canonical replayable argument validation, no `{}` substitution), F4 (terminal usage from `message_start`/`message_delta` only, consistent overflow/unknown usage), F5 (pre-allocated memory bound + incremental terminal frame emission), F6 (HTTP dispatch forced choice & unsupported checks), F7 (direct quota deltas, fail-closed unknown consumption, distinct fallback credentials/payer, interrupted fragment & elapsed deadline checks, fallback Bifrost usage), F8 (`claude-sonnet-4-6` exact fixture, error delivery, replay roles/leading text), Rustdoc, and PR #363 Governance.
- **Verified evidence on merged commit `cb5b17fffb`:** `dev:test -- wyrd-gateway 'all()'` (118/118), `dev:test -- wyrd-spec` (24/24), `dev:test -- wyrd-skald-spec` (11/11), combined Python OpenAI + native client journeys under Postgres (29/29), `test:ingress:journey` (reused from unchanged relay code `bf6e29f3d8`), Clippy `-D warnings`, `lint:workspace:governance` (base `09caa89e43bc`, 18 changed Rust files), `fmt:check`, `check:deps`, `codegen:check`, `py:lints`, `py:typecheck`, `git diff --check`.
- No open findings. Ready for PR and immediate merge.

## TASK-010 · 2026-12-31 (Round 4)

**PASS** at candidate `4bfcbf134dc4bfab736580c7590d0b717320349d` (code `0c2115ecb8`, Rust tested at `1d981202b3`, PR #363 merged at `e24e0bfc27`, base `ac4bfb164cc16717075818b78dcfbfdf299948ec`).
Independent Codex `gpt-6.3-astra`, medium effort, read-only `$wyrd-task-review`.

- **All findings closed:** F1 (PR #363 Governance with `wyrd-gateway` crate-root opt-in, 0 `#[allow]`), F2 (`strace -e abbrev=none -s 0` full-tree tracing, 17 unreadable trace rejections, TCP + `sendmmsg` bypass self-checks), F3 (all 6 observed betas + incoming/outgoing `anthropic-version`), F4 (`claude-sonnet-4-6` buffered/streamed model identity), Rustdoc.
- **Verified evidence:** `test:gateway:coding-clients claude`, `test:gateway:native:inner` (27/27), `wyrd-server-gateway --lib` (110/110), `wyrd-gateway` + `wyrd-skald-providers` `--lib` (169/169), `py:test:gateway:native:inner` (9/9), `test:ingress:journey`, `test:principals:integration`, Clippy `-D warnings`, `lint:workspace:governance` (base `95ac55b08122`), `fmt:check`, `check:deps`, `codegen:check`, `py:lints`, `py:typecheck`, `docs:check`, `git diff --check`.
- No open findings. Ready for PR and immediate merge.
