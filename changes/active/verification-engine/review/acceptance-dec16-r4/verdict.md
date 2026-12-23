# ACCEPTANCE_FIX_REQUIRED

Acceptance mode for [revision 4](../../spec.md), TASK-001–010 and [supplied probes](../../acceptance.md). [FIND-007-3](findings-validation.md) now concerns only the Python and TypeScript selector names. The Rust fixture correction preserves the required runtime proof. No spec decision remains.

## Subject and coverage

Citation-engine WORKING_TREE at HEAD `d7d81b501930508cdf38680e3ef962417d508d2a`. Binary git diff HEAD SHA-256 `3eba8286de8b29fcc62e4a685169a3a9f54d0a3ffa6646c8bfd709faff198a29`. NUL-sorted untracked paths through xargs -0 sha256sum and sha256sum, excluding this review directory, give `ea29b29fb70b93b89f75d6a19445345bf76f13adf979c908201cafd0f3d9aeba`.

[Discovery](task-review-behavior.md) checked the Rust journey, server handoff and naming rule. I traced both request paths and compared the three selectors with TESTING.md and the executable acceptance rules. The [round 3 matrix](../acceptance-dec16-r3/verdict.md) and [round 2 assignments](../acceptance-dec16-r2/verdict.md) cover unchanged authority and the 22 prior closures. No new authorization, lifecycle, storage, deployment or ownership decision requires another specialist.

| VE | Planned evidence | Result |
|---|---|---|
| 01–14, 17–26 | Unchanged rows and owner checks from the linked matrices, including settlement, projection, retirement and cutover | PASS |
| 10, 15–16 | 007.1 keyed readback, server unkeyed removal, same-ID status, detail, File and denial checks | PASS |
| 15 | 007.1 and acceptance.md:121–123 shared SDK selector names | FAIL FIND-007-3 |

## Evidence and convergence

I checked the coordinator's logs 1–6 in /tmp/ve-r2-_p05upqs. The unchanged probes yielded 22 passes and four expected baseline failures. C1 found zero routine direct single cases, B1 saw six physical names, Q1 reached 42P01 for the absent queue and W1 repeated producer 000 in flush 001. C2 and S1–S5 passed.

Future behavior and TDD remain planned. No implementation, benchmark or migration was verified. This round resolves the prohibited SDK control and introduces a naming mismatch in the same story. Limit the next review to selector alignment and preservation of the distinct fixture boundaries.
