---
name: wyrd-complete
description: Finalize a passed Wyrd change by writing one compact completed record and removing its active specification and task packet. Automatically invoked by wyrd-change-review after PASS.
---

# Wyrd Complete

Own the bounded write transition from a passed active change packet to one
durable completed record. This skill is normally invoked automatically by
`$wyrd-change-review`; developers should not need to remember a separate step.

## Require completion authority

Require the `PASS` output from the immediately preceding final change review,
including the pinned target, reviewed base revisions, the complete
`changes/active/<slug>` packet, task-review closure, acceptance matrix,
completion payload and any verified merge references. For merged work,
require the reviewed `main` revision containing the accepted slices. For
combined review use the pinned local candidate before publication.

Read `AGENTS.md` and
[spec-driven development](../../../changes/spec-driven-development.md).
Read the active spec's materially relevant architecture links. Work on
the reviewed slice branch or a separate completion worktree at the pinned
trunk commit. Require `HEAD` and the active packet to match the reviewed
target before writing. Leave the caller's `main` checkout alone. Do not
reinterpret the spec or repeat final review.

Stop with `BLOCKED` if the review did not return `PASS`, the reviewed target
changed, the active packet is incomplete, the completion payload lacks credible
evidence, or lasting behavior is missing from or contradicts current
architecture authority. Missing required architecture or product documentation
is a `MISSING` implementation finding. Return it to the caller for the
integrated review entry.

Derive `<slug>` from the single reviewed directory entry under
`changes/active/`, not from unchecked caller text. Accept only a lowercase
single path segment composed of letters, digits, and internal hyphens; reject
separators, traversal, empty segments, and ambiguity among multiple active
changes. Record one ISO completion date and derive `<year>` from that date.

## Write the completed record

Create `changes/completed/<year>/<slug>.md` from only the approved spec, reviewed
tasks and evidence, and the change-review completion payload. Use proportionate
Markdown containing:

1. change ID, completion date, reviewed target and actual merged PRs with
   their resulting commits. For a pending merge record the candidate,
   review round and PR reference if known. Never infer a merge, deployment
   or release from PASS.
2. intent and user or operator value;
3. accepted externally observable behavior and remaining release conditions;
4. lasting invariants and constraints;
5. material decisions and rationale;
6. approved spec revisions and material deviations;
7. compact acceptance-to-evidence closure; and
8. links to current architecture, contracts, code owners, and tests.

The record is historical context, not a replacement for current architecture.
When the reviewed packet contains `design/`, consult its notes and relevant
supplements to preserve lasting rationale consistent with the approved spec
and shipped behavior. Exploratory proposals are not shipped facts. Condense
useful context into the completed record before retiring the folder; do not
leave links to files that completion will delete or copy the design transcript.
Do not retain task checklists, Red-Green mechanics, review conversation, command
transcripts, agent metadata, branch scheduling, or worktree state. Do not create
an ADR for every change; link a focused existing or newly approved decision
record only when the change contains an architecturally significant decision.

Never overwrite an existing completed record blindly. When both the completed
record and active packet exist, resume only after proving that the record
represents the same reviewed target and completion payload; otherwise return
`BLOCKED`. When the active packet is already absent and the record matches the
passed change, return an idempotent `COMPLETE` without writing.

For an initiative, preserve the shared design and roadmap. Include the
initiative reference in the completed record. Return the matching roadmap
entry to the caller for the [delivery update](../../../changes/spec-driven-development.md#delivery-sequence).
Completion alone does not establish release.

## Retire the active packet

Validate the completed record before removing `changes/active/<slug>/`. Delete
only that exact active packet. Do not modify production code, tests, generated
artifacts, or architecture documents during completion. Preserve unrelated
working-tree changes and stop if they make the reviewed target ambiguous. The
active path must be unchanged from the reviewed target. The destination must be
absent or be the exact matching record from an interrupted retry; any other
staged, unstaged, or untracked change at either path returns `BLOCKED`.

Run `git diff --check`, inspect the complete completion diff, verify that the
completed record exists and the exact active packet does not, and confirm that
all repository-relative links resolve. Create a commit only when requested.
Return the edits for review in the same slice before publication. After
integration use a small documentation PR based on the reviewed `main`
revision. Follow the
[delivery sequence](../../../changes/spec-driven-development.md#delivery-sequence)
without reopening product acceptance for record-only edits. Do not retire
any other active packet.

Return `COMPLETE` or `BLOCKED` with the completed-record path, reviewed target
identity, verification status, and any delivery action still requiring human
authorization. Do not repeat the completed record in chat. Completion never
merges, pushes, deploys, or grants product authorization.
