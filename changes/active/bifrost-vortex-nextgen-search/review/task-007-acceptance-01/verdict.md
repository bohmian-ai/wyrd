# TASK-007 acceptance review 01

**ACCEPTANCE_FIX_REQUIRED** for [all four cases](../../tasks/TASK-007-ranking.md#acceptance-in-order).
Neither slice is released. Revise the observations in the existing cases
and resubmit them together. The six [validated findings](findings-validation.md)
are evidence gaps in proposed scenarios. No specification change is required.

## Decision and proof matrix

[Approved revision 4](../../spec.md) governs the supplied-input operations.
[Oracle](../../../../../architecture/bifrost-design.md#immutable-planning-and-source-authority)
retains authorization and completeness. Paths below start at
`crates/vala/vala-bifrost-redux/src/vortex/`. Each row assesses the proposed
proof at the starting source under [executable acceptance](../../../../spec-driven-development.md#executable-acceptance).

| Case and requirements | Decision and observation boundary | Proof | Finding IDs |
|---|---|---|---|
| 1 · 005, 006, 016 | Ordinary Arrow rows through text/stats.rs into both text/eval.rs score paths. Verify duplicate rows, expansion rarity and zero statistics reads on filters. | FAIL | FIND-007-1, FIND-007-2, FIND-007-5 |
| 2 · 005, 006, 012, 016, 017 | Authorized occurrences and sensitive extraction through variant/history/search.rs into global distinct statistics and A2. Distinguish population membership from winner filtering and observe retained charges. | FAIL | FIND-007-2, FIND-007-4, FIND-007-5 |
| 3 · 005–007, 012, 016 | Replayable Answer and Candidates inputs into bounded field and source selection. Observe shared row debits and interruption within fold, replay and tie comparison. | FAIL | FIND-007-3, FIND-007-6 |
| 4 · 007, 012, 016, 017 | Winning coordinates through evidence selection and excerpt output. The selected-byte boundary is specified. Shared row, memory lifetime and reducer interruption proof remains incomplete. | FAIL | FIND-007-3, FIND-007-5, FIND-007-6 |

## Review scope and limits

[Behavior](task-review-behavior.md) covered the complete flow, consumers,
rules and TDD. [Invariant](task-review-invariant.md) covered shared grants,
lifetime, cancellation and bounded selection. [Domain](task-review-domain.md)
covered visibility and sensitive content. A fresh [validator](findings-validation.md)
reconstructed the paths and checked each proposal independently. Existing
owners stay within one crate. No cross-tier migration, new ownership
boundary, service recovery or persistent format change calls for separate
repository, maintainer or system review.

This is the first acceptance review. All four joined operations are new.
TDD is `NOT_APPLICABLE` for each. Existing scoring and candidate behavior
is preserved. There was no test delta, baseline RED, candidate execution
or implementation verdict. No new external waits are proposed. The
[execution prerequisites](../../tasks/TASK-007-ranking.md#release-and-execution-order)
still require both local Vortex gates before implementation. The benchmark
hold remains active.

## Immutable subject

Only repository at `/home/thorrester/orca/workspaces/wyrd/searc`.
WORKING_TREE at `6ddd2ebe11b4d2eb7cb64b5d89ac989768ea649a`.
The untracked manifest hashes sha256sum output for nonignored untracked
repository-relative paths sorted in C byte order, excluding only this
review directory. SHA-256 identities follow.

```text
fa373e89138eca34caf498464606373e6bb6cd162cf695cab4e3e1e0b5d3be0c  git diff --binary HEAD
67fd8352741b36d0046c8883cfca998b7bb8d980a55a06392a4efa9394729161  untracked manifest
7e07e27fdb198d02bc2ae7554429087ac4e2f78ebecb18b2d047a198b0b939f9  spec.md
c2d2db1bdda41a8d7973903ca3b60ba53b7edced5776ddb3174343bb74a69e74  plan.md
61f713aae1cd80c56bad56c24260744b9ec2ec82d5d037e08cb84c4a2a8d0070  tasks/TASK-007-ranking.md
```
