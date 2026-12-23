# Reducing the repository test count

**Aim for 10–20% fewer tests across the repository.** The [inventory](inventory.csv) counts 10,387 source declarations. A net reduction of 1,039–2,077 would leave 8,310–9,348. The [candidate ledger](reduction-candidates.csv) identifies **1,042 potential net cuts, leaving 9,345 declarations (10.03% fewer)**. This reaches the lower edge on paper. Four rejected cuts or four new tests would put it below 10%.

Only **52** are candidates to remove a whole test without moving assertions. **990** would fold checks into a smaller set of tests. Report those separately. The evidence does not support discarding 10% of the behaviors or promising 20% fewer tests.

## Where the cuts come from

Each source declaration appears at most once. The initial deletion and journey rows include all affected packages. The subsequent rows cover additional groups only.

| Review | Declarations involved | Remaining | Outright cuts | Consolidated away | Net fewer |
|---|---:|---:|---:|---:|---:|
| [Previously agreed retirement scope](retirements.md) | 37 | 0 | 37 | 0 | 37 |
| [Previously identified journeys](journeys.md) | 151 | 53 | 0 | 98 | 98 |
| Additional Vala and Bifrost | 494 | 199 | 8 | 287 | 295 |
| Additional Wyrd crates | 327 | 129 | 4 | 194 | 198 |
| Additional wyrd-spec | 292 | 108 | 0 | 184 | 184 |
| Additional shared crates | 189 | 69 | 0 | 120 | 120 |
| Additional Skald | 109 | 47 | 3 | 59 | 62 |
| Additional SDK, UI and docs | 89 | 41 | 0 | 48 | 48 |
| **Total** | **1,688** | **646** | **52** | **990** | **1,042** |

The other 8,699 declarations are outside this shortlist. The expanded review adds 15 proposed deletions and 892 potential consolidations beyond the earlier scope. Apply the same coverage review to all new candidates. The earlier agreement on 37 deletions does not preapprove the additional 15.

### Reading the ledger

Filter by `scope`, `action` and `source`. The 682 rows list the source paths, declaration lines, test names in matching order, current and remaining counts, net reduction and either a proof obligation or the linked audit's filename. Rust lines identify test attributes. Other languages use the start of the declaration. For original deletions the listed test goes away and its proof is in the referenced review. For expanded deletions the first entry is the survivor. For consolidation the first entry anchors the combined test. Retain exact selectors or migrate their callers. A source line is a way to find the audited case in this worktree, not a stable test identifier.

### What earns a cut

- **Use the stronger test.** [Two memory and disk floor checks](../../../../crates/vala/bifrost-storage/src/resources/tests.rs#L1362) merely require an error. [The same two snapshots](../../../../crates/vala/bifrost-storage/src/resources/tests.rs#L650) already require the exact InvalidPlan variant. Keep the stronger test.
- **Remove duplicate setup and assertions.** [The two memtable tests](../../../../crates/vala/bifrost-ingest/src/scribe/memtable/tests.rs#L1825) both insert one row and immediately check that it does not seal. Neither reaches the historical size threshold or waits for inactivity. Keep one accurately named test and make no claim about either unexercised condition.
- **Use one assertion shape.** [The stage planner](../../../../crates/wyrd-spec/src/verification/plan.rs#L325) can compare each graph to its own exact stage sequence. Preserve the linear count, sorted diamond middle and disconnected roots. The missing-dependency and cycle witnesses still need independent checks.
- **Reuse the actual result.** [The OpenAPI journey](transport-journeys.md) can check one served document 22 ways. Keep the request through the real router, report each broken check and preserve the separate live requests. This group contributes 21 fewer declarations and 21 fewer starts. Count each in its own measure.

## Why the boot and test totals differ

The [server estimate](journeys.md#full-candidate-inventory) counts 147 avoidable starts. The 53 Python, TypeScript and Rust SDK cases sharing seven deployments retain their individual identities, contributing zero cuts here. In the other groups, [transport](transport-journeys.md) has 47 declarations going to 12, [registry](registry-journeys.md) 30 to 11, [platform](platform-journeys.md) 18 to nine, [verification](verification-journeys.md) 14 to six, [MCP and CLI](gateway-journeys.md) 12 to five, [Bifrost](bifrost.md#concrete-pilot) 15 to four, [additional Bifrost](bifrost-journeys.md#forge-and-scribe) 13 to five and [Rust SDK diagnostics](rust-sdk-journeys.md) two to one. That totals 151 to 53. One test can start multiple servers.

Excluded from the count are the three parameter rows in the agreed cut, duplicate lane invocations, conditional SQL retirements, optional peer cluster groups and any savings from caching or scheduling. The second pass also excluded 35 possible reductions across 16 Python and TypeScript integration groups to preserve independently named SDK outcomes, two Rust groups crossing feature or platform gates and one extractor already in the original 37.

## How to verify the target

1. Start with exact duplicates and shared expensive setup. For every consolidation, show what setup, fixture code or assertion logic is actually removed. Reject wrappers that only call unchanged tests, tables that branch by case, or combinations that require new mutable dependencies. Each row needs its own expected result and failure label. Keep independently important failures selectable.
2. For each group compare the source and collected IDs in the affected lanes, including features, ignored selections, platforms and SDK surfaces. Confirm the same real trigger and assertion still fail on the original regression. Keep separate cases if a dependency, early failure, shared state, timeout or missing prerequisite could hide a required outcome.
3. Recount the same inventory after the change, including new tests. Separately report changes in unique runnable cases from ordinary discovery. A parameterized declaration can generate many cases and a Rust loop can retain many inputs. Do not credit a declaration-only rewrite as reduced execution. The ledger estimates source structure. It does not establish a 10% reduction in collected tests, executed scenarios or minutes. No baseline timing run is needed.
4. Report any shortfall instead of weakening coverage. Keep the [six-run acceptance requirement](workflow.md#proof-of-an-hour) independent. A smaller suite can still take longer if consolidation serializes work.
