# CLOSE-002 r2 remediation review subject

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh`.
- Original base: `40fbc7387d50c9bb1c5e9a9369b3079623f65acc`.
- Prior candidate: `5b08e84fad77b85e1f6bfbb6f7706fdcbedd5691`.
- Candidate: `ceb4e81c1b9ad2c0a7813bbe2cd133aaf441307c`.
- Remediation diff: `git diff 5b08e84fad77b85e1f6bfbb6f7706fdcbedd5691 ceb4e81c1b9ad2c0a7813bbe2cd133aaf441307c` (six commits).
- Cumulative diff: `git diff 40fbc7387d50c9bb1c5e9a9369b3079623f65acc...ceb4e81c1b9ad2c0a7813bbe2cd133aaf441307c`.
- Approved spec: `../../spec.md`, SPEC-wyrd-ui-refresh revision 7.
- Original task: `../../tasks/CLOSE-002-observe-verify-reconciliation.md`.
- Prior verdict, validated findings and implementation evidence: `../CLOSE-002-r1/` including `CLOSE-002-R1-remediation.md`.
- Excluded preexisting working-tree drafts: `design/notes.md`, `design/closeout-003/`. Prior r1 reports/evidence are untracked, supplied review context; they are not candidate source changes.

## Navigation

- Observe layout renders trace totals and owns the selected metric group-key read; FacetRail formats trace facet estimates. Consumers include Observe, Verify and WyrdView; exact signals must keep exact formatting.
- Metrics GET delegates to existing `untilDeparted` and portable metric loaders. Browser cadence/chart, key picker and name search consume this route. Proof is in `ui-pages.test.ts` and `ui-pages.integration.test.ts`.
- Verify page owns lazy facet controller identity and settled population state; `ui-pages.test.ts` covers a superseded late response.
- Bifrost table tests pin managed envelope order/type/nullability and promoted table widths. Scribe replay and its persistence tests own current-schema restart/identity behavior. Bifrost architecture owns rebuild/no migration semantics.
- Source tracing starts with CodeGraph. Prior r1 subject maps unchanged cumulative owners and consumers.

## Independent assignments

- `ponytail_rev`: fresh remediation validator; all five closure checks, affected UI paths, proof strength and carried-forward acceptance coverage. Writes `findings-validation.md`.
- `domain_rev`: persistent-data specialist; removed historical WAL test/fixture, current-schema replay coverage, envelope expectations and architecture consistency. Writes `task-review-domain.md`.
- Root orchestrates and records the reconciled verdict; it does not independently review or validate findings.

The specialist is selected because deleting recovery coverage extends beyond the prior envelope assertion correction. Further discovery/specialists are added only for material unresolved coverage or a newly proposed blocker requiring separate validation.
