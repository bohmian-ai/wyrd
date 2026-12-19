# Gateway Controls · Capture

[Interactive mock](index.html) · [C](c.png) · [Default](metadata.png) · [Response](response.png) · [Both](both.png) · [Dark](dark.png) · [Narrow](narrow.png) · [Styles](study.css) · [Interaction](study.js)

**C · Individual fields approved.** The saved policy is metadata only. Each comparison shows a draft that adds requests. Try adding responses, discarding, then saving a response-only draft. Clear both to return to metadata only. The study changes local fixtures only. Usage and Roles display destination descriptions. No payload data is loaded.

## Comparison

[Cloudflare](https://developers.cloudflare.com/changelog/post/2026-03-17-collect-log-payload-header/) can omit request and response bodies while keeping log metadata. [Vercel](https://vercel.com/i/what-is-an-ai-gateway) describes Gateway retention of metadata without prompts or responses. [Portkey](https://portkey.ai/docs/product/administration/configure-logs-access-permissions-in-workspace) separates full log and metadata access. [LiteLLM](https://docs.litellm.ai/docs/proxy/ui_logs) makes content opt-in for spend logs, independently of other callbacks. The layouts apply those conventions to Wyrd’s supported fields.

## Rebuild boundaries

- One workspace policy. Collapse Disabled and Metadata into one visible state. [Both omit content](../../../../../../crates/wyrd-spec/src/gateway/policy.rs#L511). An unchanged policy needs no write. For an explicit return to metadata only, use Metadata with no fields. For one or both fields, use Payload with exactly those fields. Compare effective selections for dirty state. Keep backend enum changes outside this visual decision.
- Preserve the independent Capture save and discard boundary. No extra reads on selection. Show the saved state until a successful response. A failed save preserves the draft. Disabling content affects future calls and has no deletion effect.
- Approved for the rebuild. All capture modes stage without waiting. A full queue drops the recording and increments tenant loss in Overview. Preserve authorization, budgets and settlement independently. The [current standalone rule](../../../../../../architecture/wyrd-design.md#L854) can wait and refuse a call. Revise that rule in the spec handoff. Reuse the Scribe outbox and existing loss reporting. See [OpenTelemetry queue behavior](https://opentelemetry.io/docs/specs/otel/trace/sdk/) and [Envoy dropped logs](https://www.envoyproxy.io/docs/envoy/latest/configuration/observability/access_log/stats).
- [Redaction](../../../../../../crates/wyrd/wyrd-server/src/components/gateway/capture.rs#L1010) masks recognized secret fields. Free text can contain sensitive data. Do not promise anonymization. Captured content counts toward stored ingress. [Payload access](../../../../../../architecture/bifrost-design.md#L2591) requires gateway_payload:read even in predicates. Managing capture does not itself confer read access.
