# Manage storage and delete a file

Approved layout C. [Open the offline study](index.html) and switch example states in the review bar. The prototype uses synthetic data. Reload to reset it. [Source](study.js) · [Styles](study.css) · [Approved accounting design, sections 4 and 7](../usage/delivery-plan.md)

**Approved layout.** A workspace admin at capacity wants to resume uploads. The largest object is a 3 GiB model file. Selecting it explains who owns it. Select **Deletable files** to find the 2 GiB upload, inspect the exact ID, confirm deletion and refresh. Keep the list, selection and scroll position together on desktop. On narrow screens close the inspector to return to the list. Open on the list before any explicit selection. The review screenshots show an active selection.

## Wyrd today and the proposed view

[Usage permissions](../../../../../../architecture/wyrd-design.md#L3895) allow summaries. The [security posture](../../../../../../architecture/wyrd-security-posture.md#L1010) and [File route](../../../../../../crates/wyrd/wyrd-server/src/components/storage/routes.rs#L346) require an explicit workspace-wide storage:delete grant even for administrators. The [storage service](../../../../../../crates/wyrd/wyrd-storage/src/service.rs#L831) resolves a completed upload by ID. Only an unbound File can be deleted here. No raw key, bulk cleanup, inferred unused status, trash or undo.

The proposed inventory opens from Settings → Usage → Manage storage. Return to the same report month. Storage always reflects the latest confirmed measurement. The sample is a separate full-capacity scenario from the Usage study. Use the approved cursor read of up to 100 authorized objects, largest first with a stable tie-breaker. Apply the [deletable filter](filter.png) and visibility before paging. No per-row reads. The meter covers all standalone bytes, including inaccessible objects. Size bars compare visible objects to the largest on the page. Never infer a total from visible rows.

- Summary only reveals no identifiers or counts. Read only exposes authorized objects without deletion controls. A delete grant alone cannot enumerate objects.
- Card file opens the permitted exact version. Managed objects have no direct delete. Bifrost table retention stays in [Data expiration](../expiration/c.png). Changing retention does not free standalone capacity.
- [Confirm](confirm.png) shows the full upload ID, measured size, content type and broken-reference risk. Recheck access and ownership on submission. Disable repeat submission. A 403 removes the action, a 404 refreshes without claiming success, and a 409 explains a new binding. For interrupted responses recheck before retrying. Never expose unauthorized owner details.
- After 204 remove the row and show refresh pending. Preserve the last confirmed capacity until a newer measurement covers deletion. Fresh measurement shows 8 of 10 GiB. In the Individual fixture 30 GiB accepted still costs USD 20 including the base fee. No historical reversal. Refresh advances a local example with independent objects. Production must take the measured value even if shared bytes yield no saving.

## Comparable workflows

| Product | Observed behavior | Implication for Wyrd |
| --- | --- | --- |
| [Datadog](https://docs.datadoghq.com/account_management/delete_data/) | Log deletion has a dedicated permission and confirmation. | Check permission and show the exact target. Wyrd has no cancellation window. |
| [Grafana Cloud](https://grafana.com/docs/grafana-cloud/send-data/logs/delete-log-lines/) | Logs leave search before physical deletion completes. | Distinguish action success from confirmed capacity. |
| [GitHub Actions](https://docs.github.com/en/billing/concepts/product-billing/github-actions) | Removing artifacts reduces current storage while accrued usage remains. | Explain what changes on the bill. |
| [Sentry](https://docs.sentry.io/api/releases/delete-a-project-releases-file/) | A release file may remain physically stored inside a bundle. | Respect ownership and avoid promising a byte refund. |

These are workflow precedents. The inspector is a Wyrd design choice. Carry access, stale ownership, over-cap cleanup, replay and delayed measurement into the existing delivery plan's server and browser journeys.
