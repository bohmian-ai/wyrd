# TASK-004A-R1 review subject

- Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping.
- Prior candidate/base: 08b8c340c4d278359625eecea382fe30f609d76d.
- Candidate: 19995d10769fa08b1fda4aa027dfb5156f5877e0.
- Fix/test/evidence commits: 40c8f51db, 37da297ee, 19995d107.
- Cumulative base: 10d1d8e3a8d27650892d54aec05251efc1f4dac0.
- Original correction: ../../tasks/TASK-004A-standard-sdk-projections.md.
- Remediation: ../task-004a-08b8c340c-20261123/TASK-004A-R1-preserve-mappings-and-prove-limitations.md.
- Prior verdict and findings: ../task-004a-08b8c340c-20261123/.
- Contract: assigned revision 10 requirements unchanged by current approved revision 11, which adds unrelated TASK-008 MLflow smoke. Current authority/remediation documents are frozen by authority-fingerprints.json.

Review immutable source via git show/diff. Working-tree test_experiment_reads.py has an additional uncommitted fixture teardown edit; it is excluded from the candidate and cannot establish committed-candidate closure. Other dirty files are authority/planning or earlier review records, not this implementation. Do not modify source or task files.

## Navigation and assignment

Fresh remediation ponytail reviewer owns closure of both findings, latest changes and affected consumers/rules, cumulative evidence applicability, TDD and tests. Paths: SDK src/experiment.rs mapping normalization and start/set_labels/log_table; authored experiment.pyi; integration/test_experiment_tracking.py public real-server journey; unit/test_experiment_reads.py local HTTP/native projection; original task evidence. Existing shared serializer/domain/client owners must remain unchanged. Prior TS/native context/DTO evidence carries only if unaffected.

No additional discovery specialist initially: bounded Python input normalization plus read fixture/evidence; no SQL/security/persistence/shared lifecycle production owner changed. One fresh independent focused validator will check any new blocking proposal before retention.
