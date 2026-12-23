# Independent validation of the offline findings

The validators reviewed the immutable snapshot `fb90e870f5c5acffb8007dcb7acf2431b991798a` against SPEC-server-citation-index revision 1. They inspected source and recorded test evidence without modifying or rerunning the implementation.

## SDK and benchmark

A separate validator confirmed the six SDK closures and SDK-NEW-1 (REQ-009, evidence gap). The raw Control A comparison in `sdks/wyrd-sdk-python/tests/unit/test_policy_citations_benchmark.py:420–432,551–575` takes the final text part of the first user message. A hint in another text part or the CSV wrapper would leave the compared pair unchanged. See `benchmarks/policy_citations/control_raw.py:50–52,73–79,112–118,129–138`. The integration assertions at `tests/integration/test_policy_citations_benchmark.py:161–188` cover the Wyrd arm. The validator found no actual extra hint in production.

## Server

A second validator confirmed the revised server FIND-001-1 and both new server defects. Server FIND-001-2 through -9 remain closed.

- **FIND-001-1**. `wyrd-extract/src/extract.rs:744–779,871–895` expands pointers before `hosted/workspace.rs:1861–1868,1953–1967` admits them. `hosted/evidence.rs:285–307,1046–1074` retains uncharged vectors. A 4096-byte key repeated for 10,000 leaves requires at least 39 MiB of pointer text. Cover inspection and fallback lines as well.
- **SERVER-NEW-1 (FIND-001-10)**. `hosted/index.rs:237–253,310–313,337,375–380` can publish data above the reload cap. For a 1 MiB text limit, 65,536 CSV rows of 100 empty cells occupy 6.25 MiB of input but exceed 18 MiB serialized. The 17 MiB read cap forces another extraction after a miss.
- **SERVER-NEW-2 (FIND-001-11)**. `hosted/evidence.rs:1046–1074` and `hosted/index.rs:198–225,331–339` allow two GETs for two separately authorized slots holding the same nonretained key. The operation must preserve source checks and reuse verified work.

SDK-NEW-1 maps to FIND-001-12. These are source-based counterexamples. Neither validator ran the proposed regression tests. The approved behavior is sufficiently specific for remediation.
