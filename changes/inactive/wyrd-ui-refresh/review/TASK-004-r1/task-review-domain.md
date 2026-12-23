# TASK-004 persistent accounting boundary review

Subject: base `0fcf7c6daae6c28d482b2894379af68d754213e8`, candidate `34e9401cf19acca6fc9cc3745f428a412f081f86`; cumulative two-dot diff. Approved spec revision 4 governs the task's stale revision-2 metadata. Reviewed source remains immutable.

Scope: REQ-012–016 accounting calculation, accepted-row/staged/publication custody, object completion, delivery recovery, receipt cleanup, tenancy and foreground waits. Authority read: AGENTS.md; maintainer style; revised task-review skill, TESTING.md, implementation-execution.md and spec-driven-development.md from the maintainer-named worktree; spec requirements; design/usage.md; implementation-plan.md rulings; architecture/bifrost-design.md ingress accounting and persistence sections; architecture/wyrd-security-posture.md usage permission section. Only nested AGENTS.md found under the relevant trees belongs to wyrd-sql, whose SQL source is outside the task's changed SQL owner.

## Findings proposed for independent validation

### DOMAIN-01 — INCORRECT: object completion identity expires while completion remains replayable

Requirement: REQ-012 and REQ-014 require once-only intake across retries/reconciliation and generations. design/usage.md, object intake section, explicitly requires durable duplicate resolution.

Locations: `crates/wyrd/wyrd-server/src/components/storage/routes.rs:282–305`; `crates/wyrd/wyrd-server/src/scribe_outbox.rs:1623–1631`; `crates/vala/vala-sql/src/queries/scribe_batch_commits.rs:411–429,538–540`; `crates/wyrd/wyrd-storage/src/service.rs:560–584`; `crates/vala/vala-bifrost-redux/src/usage.rs:280–309`.

Starting state and trigger: complete a still-retained File/Card upload, publish its inventory generation, allow its storage.objects Scribe receipt to leave ordinary retry history and be cleaned, then invoke the supported completion replay for that same completed upload. Default receipt history is one hour or 10,000 identities, whichever is crossed first. The upload API explicitly accepts Completed status and returns the same completion instant; it imposes no corresponding replay deadline.

Expected: reconciliation preserves the existing content intake without another charge. Actual: every replay constructor still sets `intake: Some(...)`; the sole deduplication is its Scribe batch key. Cleanup protects unresolved usage_hourly receipts only, not the storage.objects receipt of a replayable completed upload. Once that receipt is removed, the replay is accepted as new inventory rows and the meter adds the same content length and object count again. Metering does not inspect an existing intake identity set. An independent identical-content upload must still count separately.

Evidence: source flow above; `deleted_objects_survive_completion_replay` tests immediate replays only and never advances receipt custody/cleanup before re-completion. The supplied result therefore does not falsify this cleanup path.

Consequence: a tenant's logical ingress grows on a later legitimate retry, despite no new object intake.

Smallest correction boundary: ObjectInventory/completion's stable intake and reconciliation semantics, coordinated with the existing durable receipt owner. Preserve deduplication for the complete supported replay lifetime or durably distinguish already-recorded reconciliation before metering; do not replace it with a process-local set. Add a focused real completion → publication/receipt cleanup → replay → usage-read test proving one content charge and a distinct new upload charge.

### DOMAIN-02 — MISSING: retained Gateway binary producers bypass the shared object intake owner

Requirement: REQ-012 includes newly generated retained evidence and opaque logical intake; REQ-014 covers durable object producers through the shared completion owner. design/usage.md:114–120 expressly includes newly captured binary content and uncovered durable object producers.

Location: `crates/wyrd/wyrd-server/src/components/gateway/capture.rs:803–829` (`PayloadObjects::persist`), called by `CallCapture::persist` at 633–635. Related changed owner: `components/storage/inventory.rs` and `usage.rs::object_intake`.

Starting state and trigger: enable the existing payload capture policy and execute a Gateway call whose selected content contains supported retained binary data. PayloadObjects persists the tenant-qualified bytes and publishes references in captured call evidence.

Expected: logical completion of those retained opaque bytes reaches ObjectInventory and the shared background meter once, with retry/reconciliation identity. Actual: the producer only calls storage get_object/put_object/get_object and never records ObjectInventory completion. The calls row contributes the reference's logical fields, but no object_content entry includes the referenced bytes. The only constructors supplying ObjectIntake are the upload completion helpers. Captured binary objects are also absent from the inventory-based stored-bytes measure.

Evidence: source traces and all ObjectFact/ObjectIntake producer references; TASK-004's S03a proof exercises a Card artifact upload only. This is a pre-existing producer explicitly made an inclusion obligation by the approved task, not an unrelated unchanged-path improvement.

Consequence: Usage undercounts actual newly retained binary intake and retained objects for a shipped Gateway flow.

Smallest correction boundary: route logical completion from this existing durable capture producer through ObjectInventory with stable identity and correct new-intake/reconciliation semantics, retaining asynchronous capture and its existing failure isolation. Verify a supported binary capture, retry/recovery and tenant isolation through the real capture/storage/inventory/meter seam; ordinary physical Parquet copies remain excluded. No new collector or low-level PUT hook.

### DOMAIN-03 — INCORRECT: resolved delivery removes all identity custody before a stale sender is impossible

Requirement: REQ-015 requires compact resolved identity until source recovery cannot reoffer it; design/usage.md:160–167 requires resolved tombstone custody and excludes time-based retry expiry as its replacement.

Locations: `crates/vala/vala-sql/src/queries/usage.rs:339–374`; `crates/vala/vala-sql/src/queries/scribe_batch_commits.rs:538–540`; `crates/wyrd/wyrd-server/src/components/usage/projector.rs:132–167`.

Starting state and trigger: one projector holds a claimed delivery and is delayed before sending; another replica takes it over after the Postgres lease, sends and completes it. After ordinary receipt cleanup, the earlier sender resumes with the same persisted body. A queued outbox attempt surviving the projector's 30-second wait is another offer whose cancellation is not established by the wait timeout.

Expected: the old stable identity remains recognized until such offers are impossible. Actual: complete deletes both delivery and contribution rows immediately; receipt protection ceases when no delivery remains, so the ordinary bounded Scribe retry receipt can then disappear. deliver accepts its held UsageDelivery without checking resolved custody or its lease; a resumed send after receipt deletion is a new append of the same deltas. There is no compact resolved identity in the migration or complete path.

Evidence: claim returns an owned immutable delivery; the lease guards claim/takeover, not sends; complete and cleaner source above. The takeover journey resends only while receipts still exist. The cleanup test protects an unresolved delivery, then asserts cleanup is permitted on resolution; it does not attempt the older offer after cleanup.

Consequence: takeover plus delayed old offer can double-count deltas even though the ordinary replay/takeover tests pass.

Smallest correction boundary: the existing custody/receipt owners must establish when an old offer can no longer occur and preserve the compact resolved identity through that point. Add focused recovery/cleanup proof that a stale original offer following successful takeover/checkpoint and eligible cleanup leaves exact totals unchanged. Payload history need not remain forever.

## Coverage and source-backed results

- Meter-v1 widths, containers, encoding expansion, ingestion-hour partitioning and trusted tenant/table exclusion are implemented in `vala-bifrost-redux/src/usage.rs`; owner assertions cover scalar, null, recursive, sliced, dictionary/run-end, Variant and exclusion behavior. Unsupported types fail instead of approximating. The private platform exclusion is trusted SYSTEM_OWNER identity; TASK-006's future producers remain an integration seam.
- Frozen generations are metered on ScribeMemberStager's existing persistence CPU lane before encoding. The versioned hot-stage record carries optional usage; legacy absence produces no backfill. ClaimPublisher combines the moved member records once; the publication manifest persists the result. Fenced file-list publication inserts the contribution in the same transaction and validates identical pending payload on replay. No fresh contribution arises from Forge rewrites.
- Delivery ID, aggregate body and contribution membership commit together before send. Explicit tenant predicates govern cross-tenant operator writes, and freshness uses TenantConn/RLS. Migrations force RLS for all four added control tables, with operator-only access to the rollout singleton. Independent tenant isolation was traced in actual SQL, not inferred from the scanner.
- Claims use SKIP LOCKED and per-tenant membership, takeover restores the identical body, and complete atomically removes contribution payload and records the projection time. The selected oldest-first tenant list and per-tenant iteration are bounded. The supplied custody proof has real Postgres assertions for key grouping, byte bounds, live/lapsed lease handling and another tenant's progress. It does not establish the lifetime invariants in DOMAIN-01/03.
- The configured delivery limits are 4,096 rows and 1 MiB. Claim permits an oversized first contribution alone; the supplied test explicitly asserts this exception. No independent production-sized oversized generation was established here, so this is recorded as inspected behavior rather than a separate defect claim.
- Physical usage-history expiry remains dependent on TASK-009; S05b expiry is deferred and is not a finding.

## Freshness boundary independently traced

### DOMAIN-04 — INCORRECT: freshness omits accepted intake before publication

Requirement: REQ-016 explicitly includes staging/publication dwell plus projector delay, requires backlog/oldest age and provisional status, and says latest projection alone cannot certify completeness. S05c exercises delay in staging/projection; S02a establishes durable staged custody before publication.

Locations: `crates/vala/vala-sql/src/queries/usage.rs:395–417` (`UsageCustody::freshness`); `crates/wyrd/wyrd-server/src/components/usage/service.rs:150–154` (`UsageReports::read`); contribution creation at `crates/vala/vala-bifrost-redux/src/scribe/file_list_writer.rs:561–576`. The staged custody producer is `scribe/member_stager.rs` and its hot-stage record, before that SQL insert.

Starting state and trigger: accepted metered intake from a now-closed ingestion hour remains in a staged generation below its normal publication target, or publication is delayed while custody survives. The tenant has no published pending contribution for that intake. Read Usage for the closed hour after its end. This is a normal sparse-ingest/background-publication state and also a required recovery/outage path.

Expected: the report honestly conveys incomplete accounting, including the prepublication delay, rather than certifying the unrecorded hour's totals. Actual: freshness counts only published `vala.usage_contributions`, taking oldest time from `published_at`; the staged summary has no row there yet. The report consequently exposes zero pending summaries and no oldest pending instant, and `provisional` is false because `query.to <= now`. Existing `last_projected_at` can describe unrelated earlier work and does not establish completeness. When the summary eventually publishes/projects, those supposedly settled historical totals grow.

Evidence: the contribution INSERT occurs only on fresh file publication; the complete freshness SQL has no accepted/staged/unpublished input; the complete provisional expression has only published pending count and range-end checks. `accepted_rows_are_counted_once_and_read_by_their_tenant` checks its prepublication report only with a range reaching now (`usage.rs:164`) and checks pending backlog after `flush_bifrost` publishes the source (`usage.rs:165–173`). That test therefore passes without proving the required closed-hour prepublication interval. `staged_summaries_survive_restart_and_an_ambiguous_publication_once` demonstrates the real staged-before-publication state but never asserts read freshness in it.

Consequence: a tenant/export consumer receives apparently settled incomplete or zero historical usage despite accepted retained intake; oldest age also excludes its staging/publication dwell.

Smallest correction boundary: extend the existing Scribe staged/publication custody freshness consumed by UsageReports so incompleteness before publication remains visible through recovery and tenant separation. Preserve the unchanged append ACK path, normal seals/publication geometry, and background collection; no foreground usage counter or extra seal is warranted. Do not equate wall-clock passage or a latest projection timestamp with an established completeness boundary.

Closure proof: a focused real Scribe/server/client journey holds accepted old-hour intake before publication, reads that closed hour and asserts incomplete/provisional freshness and its dwell; carries the same state across the existing staged restart fixture; then publishes/projects and verifies the original-hour exact totals and honest final freshness without forcing a usage-specific seal. Add a second tenant read to establish that the delayed tenant's custody does not leak. Use the existing `wyrd-testing` Scribe journey target and repository Postgres wrapper; an exact selector belongs to the implemented test. No production scaffolding solely to manufacture historical RED is required.

## Foreground wait audit

- Incoming append/WAL/group-commit execution files are unchanged. Meter traversal and its allocation occur in the existing bounded persistence CPU lane, with no added append counter, channel, timer, ACK or SQL.
- Contribution INSERT/replay SELECT are new background publication transaction statements, outside incoming append execution.
- Delivery claim/takeover/checkpoint and the projector's outbox reservation/ACK waits are background work; failure retains custody and logs rather than failing an admitted append.
- Object completion reuses its existing inventory reservation/ACK boundary. Stable batch-key hashing occurs in the background Scribe sink. No second usage ACK is added.
- Card reconciliation reuses existing completion and inventory waits. This task changes the constructor, not the number of inventory acknowledgements.
- Usage reads add accounting/freshness SQL, Oracle aggregates and snapshot/inventory storage reads to the read workflow; they are not incoming append waits. Detailed page/query fan-out belongs to the UI/query boundary report.

## Verification limits

A focused attribution check found counterevidence to a possible cross-principal replay conflict: ObjectIntake::batch_key creates a version-8 custom UUID (`inventory.rs:124`); `scribe/preprocess.rs:508,828–829` recognizes content-derived version-8 keys and uses a zero logical digest/length instead of hashing correlation fields. Although Chunk::attributed appends the current caller pair, this pair alone therefore does not establish a batch-fence conflict for an object intake. No additional finding is proposed from that path.

Source, test assertions, cumulative diff and implementer scenario execution records were inspected. No independent Cargo command was launched in this boundary review because the coordinator owns shared-cache execution. The initial mise invocation cannot write its default state directory in the sandbox; the coordinator has a temporary-state invocation. This environmental limit is not a product finding. No benchmark or synthetic host load was run or requested. No historical RED or test ordering was used as an acceptance condition.
