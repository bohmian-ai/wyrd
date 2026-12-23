# Notification destinations and delivery history

**C approved.** [Interactive study](index.html) · [Source](study.js) · [Styles](study.css)

## Journey

A workspace admin opens Settings → Integrations → Notifications. With GitHub and Notifications available, offer both entries in [Integrations](../integrations/review.md). Preserve the direct GitHub entry in installations with only GitHub. This study begins inside Notifications.

- [C · Inspector](c.png) keeps the list stable while the admin compares targets, checks references or opens a filtered history. It sacrifices column space. Hide the connection column first, then [stack](narrow.png). [Dark view](dark.png).

Select payments-on-call, open Delivery history and inspect the timeout. The original payments-east route differs from the current payments-primary route. Follow Slack under Same execution to see the successful sibling and its override. Both dispatches refer to the same verification. Select the earlier accepted event to see what PagerDuty confirmed.

[New destination](create.png) · [Edit Slack](edit.png) · [History](history.png)

## Evidence

- [OpenObserve](https://openobserve.ai/docs/user-guide/analytics/alerts/notification-dependencies/) links destinations to templates and supports overrides. Wyrd already chose a default plus binding overrides.
- [Grafana](https://grafana.com/docs/grafana/latest/alerting/monitor-status/view-notification-history/) lets operators filter history by contact point and delivery outcome. Grafana logs attempts. Wyrd's proposed list shows one latest outcome per dispatch.
- [Datadog](https://docs.datadoghq.com/monitors/notify/notification_rules/) surfaces matching recipients in monitor configuration. Keep the reciprocal connection to [the binding](../binding-detail/index.html?layout=c).
- [Sentry](https://docs.sentry.io/pdfs/Admin-quick-reference-guide.pdf#page=2) offers Slack and PagerDuty as alert actions. This supports provider selection only. No inference about delivery receipts.

## Contract boundaries

The [delivery contract](../../../../../../architecture/wyrd-design.md#delivery) places reusable workspace destinations outside the Card catalog. Bindings own activation. Connections own credentials. The two notification providers shown here do not change the separate HTTP action contract.

For new dispatches resolve the non-secret target and selected template once. Retries preserve both and the dispatch ID. Recheck current permissions, enabled state, connection compatibility and applicable origin restrictions. Use current credentials only for that attempt. Retry eligible failures independently. Block removal while referenced. Never expose credentials or raw provider bodies. Slack success requires provider confirmation. PagerDuty acceptance makes no claim about incident creation or paging.

The screenshots use local fixtures and abbreviated IDs. The editor previews only. No live save, send, manual retry or deletion occurs. Current settings, latest outcome, reference list, history filters, sibling correlation and template provenance follow [WF-2](../../../spec.md#workflows). Keep configuration, authorization and coordination in PostgreSQL and delivery evidence in Bifrost. Bound and page history, batch latest outcomes by visible destination, and fetch only authorized detail. Distinguish missing evidence from delivery failure. Verify that changing a route during retry preserves the old target, a disabled connection prevents sending, a successful sibling stays delivered, and inaccessible bindings reveal no details.

## Test notification requested

Use [Grafana's explicit test send](https://grafana.com/docs/grafana/latest/alerting/configure-notifications/manage-contact-points/) from setup and saved destinations. Confirm the connection and draft channel ID or route. Use a fixed, visibly marked synthetic message with no verification data. [PagerDuty confirmation](test.png) warns of a possible real page. [Slack success](sent.png) means Slack confirmed the post. PagerDuty acceptance proves only event acceptance. [Failure](failed.png) gives a safe next step. Timeout means unknown delivery, so avoid automatic resends. Keep the editor open and preserve the draft.

Proposed server operation, absent from the reviewed channel contract. Reuse authorized workspace connection resolution, current credentials and provider delivery checks. Require permission to send, constrain the target, rate limit and mark test outcomes separately from verification deliveries. No new binding, execution, credential disclosure or implicit save. The interactive mock only simulates a response.
