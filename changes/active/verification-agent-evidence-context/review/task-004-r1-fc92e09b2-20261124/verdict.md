# TASK-004-R1 remediation review

**Behavioral verdict: FIX_REQUIRED.** Six of seven prior findings are closed.
FIND-TASK-004-3 is partially corrected: valid multi-batch tables now publish, but
a later refused batch can leave the Run able to end successfully with only an
accepted prefix. This was independently source-validated and reproduced against
the real TypeScript SDK, WyrdTestServer and repository Postgres.

**TDD: VIOLATED**, separately recorded. Mutation checks strengthen assertions;
they do not establish test-first history.

## Subject and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Prior candidate / remediation baseline:
  `d951b2abe590bd1cb81a956d6ac4d2b21c669fe3`.
- Candidate: `fc92e09b240376abe909276141663b95d487f7b2`.
- Original base: `cebcf868973965e9d22880b7dfc973dd32711fcb`.
- Review diff: `git diff d951b2abe fc92e09b2`; cumulative original range remains
  available. The baseline is an ancestor; no rebased patch correspondence is
  needed. This remediation range contains 11 commits and changes 20 files.
- Approved spec: `SPEC-verification-agent-evidence-context`, current working
  revision 11. Original TASK-004's revision-10 assignments remain unchanged;
  candidate revision-9 text already contains the relevant partial-failure rule.
- Original task: `../../tasks/TASK-004-experiment-recording-sdks.md`.
- Reviewed remediation:
  `../task-004-full-d951b2abe-20261123/TASK-004-R1-complete-recording-contract.md`.
- Prior [verdict](../task-004-full-d951b2abe-20261123/verdict.md) and
  [validated findings](../task-004-full-d951b2abe-20261123/findings-validation.md)
  supply unchanged acceptance evidence, not new requirements.
- Governing rules: root and Python/TS AGENTS; spec-driven development; TESTING;
  maintainer style and applicable agent guides; owning Experiment/Artifact,
  Bifrost ingest/durability and authorization contracts.

HEAD and reviewed product source remained at the candidate. User architecture
and packet edits were preserved, excluded from the implementation diff, and read
as existing approved authority where applicable. The spec/security authority
blobs remain `c32116cb83a0008711dc545a780f0b9f182dbfdb` and
`d3e040de56a07cb634707bd0d3bb93539c12e9a4`.
The final evidence commit also reformats a Python import; independent review
established no behavioral difference from `ad7ad3cf2`, so its execution evidence
can transfer to this candidate.

## Independent review assignments

One fresh remediation `ponytail-rev` reviewed all seven closures, changed code,
affected consumers, assertions and evidence, carrying forward unchanged prior
coverage. Its [findings-validation.md](findings-validation.md) is the reconciled
source of finding details. A separate focused reviewer independently checked the
newly identified multi-batch failure path in
[focused-multibatch-validation.md](focused-multibatch-validation.md), before the
main reviewer retained it. Root orchestrated and wrote this verdict; it did not
validate its own findings.

The fresh reviewer covers shared state/lifecycle, table conversion, SDK projection
and Cards materialization reuse. Additional full discovery, SQL/security or
platform specialists were omitted: no new durable store, credential owner,
authorization decision or server recovery topology was added. The Cards changes
reuse the existing verified downloader and existing permission owner. One focused
independent check was sufficient for the concrete unresolved path; no unchanged
area was reopened without an affected dependency. CodeGraph preceded source
tracing. All selected reports are present.

## Reconciled closure and coverage matrix

| Prior finding / requirement | Implementation and assertion evidence | Result |
|---|---|---|
| FIND-TASK-004-1 / REQ-007 | Shared `Experiments::download_artifact` selects exact-path current/history association and reuses Cards verified materialization. Python/native/export/stub and TS/native/public projections exist. Three SDK download journeys assert current/prior/directory bytes, no new associations and invalid/missing/denied/other-tenant refusal. DownloadOutcome reuses existing semantics. | PASS, closed |
| FIND-TASK-004-2 / REQ-003 | Python metric/parameter input dispatch normalizes Mapping through existing `plain`; real managed journey asserts plural and singular MappingProxyType readback and invalid-input refusal. | PASS, closed |
| FIND-TASK-004-3 / REQ-006 | TS native `table_batches` and per-batch shared appends support successful multi-batch and typed-empty tables; existing publication journey verifies rows and binding totals. However later definitive refusal resets shared per-call offset to zero and does not mark the logical table call incomplete. Independent real-server reproduction: first batch accepted, second batch 413, `end()` returns finished. | FAIL, incomplete correction |
| FIND-TASK-004-4 / REQ-006 | Shared Rust `log_plot_file` reads through async filesystem IO and delegates byte/image validation; TS file dispatch uses it. Rust/TS publication journeys assert PNG/JPEG files, byte-equivalent identity and mislabeled/text/missing/unsupported refusal. | PASS, closed |
| FIND-TASK-004-5 / REQ-005/008 | Shared hardware handoff records queue-refused measurements as limitations; one replaceable queued hardware-state record survives saturation. Unit and full-queue Rust journey assert preserved training metrics and explicit final limitation. Existing language projections consume this shared owner unchanged. | PASS, closed |
| FIND-TASK-004-6 / REQ-006 | Shared TableData validates ordered columns/width/scalar-null cells and infers or uses explicit types; all SDKs project into the shared table owner. Unit and three-language portable journeys read exact typed values/nulls and assert invalid/ambiguous refusal plus explicit empty/all-null registration. | PASS, closed |
| FIND-TASK-004-7 / REQ-002 | Python/TS retain the shared Experiments owner only after successful end and route repetition through durable end semantics. Native-language journeys assert same summary/status/time, different-status conflict and closed writes; failed-drain behavior remains distinct. | PASS, closed |
| Unchanged TASK-004 REQ-001/004/009 and unaffected portions of REQ-002–008 | Carry forward source-backed identity/resume, immutable/retry, native reads, existing snapshot/history, native-table ownership and language-lifetime evidence from the prior full verdict. Changed helper/projection seams were checked; the failed partial-table branch above is not waived by this carry-forward. | PASS for unaffected promises |

No new finding ID is assigned. The remaining defect is an incomplete correction
of FIND-TASK-004-3's already-required partial-failure boundary. There is no contract
ambiguity or newly added product requirement. The initial rejection from logTable
does not satisfy the separate REQ-006 prohibition on later successful finished
completion after partial acceptance.

## Evidence, disclosed choices and limits

The committed R1 record supplies six Rust journey, seven Python journey, ten TS
case and 25 shared-test execution results plus the listed format/lint/type/native
checks. Independent review inspected actual assertions and obtained fresh focused
shared/Python execution, dependency and TS package checks; exact commands and
counts are recorded in findings-validation.md. It also reproduced the remaining
defect with actual TS SDK/server/Postgres and a valid two-batch Utf8 Table: one
small first row and one 5 MiB second row. No product source or test was edited.

Download invalid-selection 422 errors reuse the existing catalog; current/prior
association resolution and Cards permission/integrity checks were traced. Ungating
the private Cards materializer preserves the public Cards operation and avoids a
second downloader. TS nonfinite portable input uses its existing JSON validation
code; the exact-int64 Arrow route and portable input typing were assessed without
inventing a new error code or bigint portable cell promise. These disclosed choices
do not create additional retained findings.

No dependency/schema/generator changed. Review ran the dependency check rather
than retaining its prior omission as an unresolved gap; generated native and
package surfaces were assessed at their existing boundary. This was focused
remediation verification, not a broad aggregate rerun. Existing native artifacts
and candidate-bound task evidence were used where noted in the validation report.
Only Linux x86_64 execution is established. No benchmark, synthetic host load,
paid provider or non-Linux run occurred. No verification/gateway/Oracle/Scribe
handler acquired a new wait; client publication/download/end reuse existing IO
owners and explicit boundaries.

TDD remains VIOLATED for download, portable TableData tests/journeys, Rust plot
journey and full-queue journey where production preceded the tests. The recorded
RED for Python Mapping/repeated end, TS chunked table/file plot and hardware unit
proof does not erase those violations. Later download/full-queue mutations are
assertion-strength evidence only.

## Handoff

Retained blocker: **FIND-TASK-004-3**. Remediation:
[TASK-004-R2-preserve-partial-table-failure.md](TASK-004-R2-preserve-partial-table-failure.md).
This is the first unsuccessful full TASK-004 remediation review; the six closed
findings remain closed. The next scope is one table-call failure-state seam, not
another full SDK implementation or a restart of original discovery.

Review implements, commits, merges, pushes and deploys nothing. It does not
automatically initiate implementation or another review.
