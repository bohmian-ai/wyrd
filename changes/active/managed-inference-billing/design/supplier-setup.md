# How Wyrd gets provider access

[Managed inference and billing](notes.md) · Supplier documentation checked 2026-12-30

This guide uses Wyrd SaaS as the operator. A self-hosted operator supplies
its own accounts, rights and credentials to the same [OSS workflow](notes.md#ownership-and-self-hosting).
Supplier agreements and actual credentials stay with that operator.
Grok, DeepSeek, Mistral and Meta Muse ship as [built-in gateway providers](../../../initiatives/gateway-access/design.md#provider-coverage).
This guide covers Wyrd's upstream accounts. Customers using managed access
skip these steps entirely.

**No supplier action at signup.** For approved stateless inference, set up
capacity once per supplier and environment. Start with one restricted
production credential where sufficient. Rotate or expand it for operational
reasons. A confirmed purchase grants access inside Wyrd. Adding a workspace
or member to an existing pool creates no new provider identity.

A commercial account means a Wyrd-owned business relationship with the
supplier. There is no universal account type or API that grants distribution
rights. There are three different credentials in this workflow.

| Credential | Holder and purpose |
|---|---|
| Supplier administration credential | A restricted provisioning process creates, limits, rotates or revokes supplier resources. Never available to the inference handler. |
| Supplier inference credential or workload identity | The gateway authenticates a managed deployment to its approved upstream. The workspace cannot read it, attach it elsewhere or redirect it. |
| Wyrd login or workload credential | The caller identifies itself to Wyrd. Wyrd checks current permissions and the workspace's spending authority. |

## One-time setup by a Wyrd operator

1. Establish a company-owned API organization with named administrators,
   recovery access and supplier billing. Separate production and development.
   Contact the supplier's enterprise or partnerships team about operating a
   paid multi-tenant gateway. A paid developer account alone does not settle rights.
2. Obtain written coverage for the actual offering, including downstream API
   calls, approved models and regions, data retention, abuse handling,
   rate limits, supplier billing units, usage exports and suspension. Ask
   whether Wyrd can create projects or keys by API, share stateless capacity,
   or must isolate customers. Record applicable limits before selling access.
3. Enable only the approved management capabilities. Store management
   credentials in operator-controlled secret storage. If the provider only
   offers a console, prepare the approved capacity before activation.
   Where permitted, prefer a workload identity over permanent key material.
4. Verify each required route, price and usage export before offering it.
   For a full-catalog contract, check capacity for every entry before checkout.
   Missing supplier access blocks the offer. Never sell complete access and leave the
   customer to acquire the remaining keys.

Suggested wording for a supplier account team

> Wyrd operates a multi-tenant inference gateway. Customers use our API with
> Wyrd authentication, choose your models and pay us from prepaid credits.
> Wyrd pays your organization directly. Can your agreement expressly cover
> this use with multiple customers sharing a production project for stateless
> inference? Which models, regions, rate limits, tenant isolation options,
> provisioning APIs and per-project usage exports are available?

## Route locations and approval

No customer region is confirmed. Every row below is pending approval.
These are candidate first calls using the [existing gateway interfaces](../../../initiatives/gateway-access/design.md#provider-coverage).
They do not establish live access or define the entire contracted catalog.

| Supplier | First upstream call to verify | Location evidence to confirm for the selected account |
|---|---|---|
| OpenAI | Stateless Responses | Check [project residency](https://developers.openai.com/api/docs/guides/your-data) for the model and endpoint. Confirm storage and processing separately. |
| Anthropic | Messages | [Inference defaults to global](https://platform.claude.com/docs/en/manage-claude/data-residency). Record the inference setting and workspace storage geography separately. |
| Gemini API | GenerateContent | [Paid service terms](https://ai.google.dev/gemini-api/terms) allow temporary storage or caching in multiple countries. Confirm processing and retention for this route. |
| Vertex AI | GenerateContent | Record the configured project and [location](https://docs.cloud.google.com/gemini/platform/resources/locations). Verify the model's processing and storage commitments. |
| TypeSafe Jev | SystemOne questions | [Default routing is automatic](https://help.typesafe.ai/articles/6650083203). A US endpoint has separate pricing. Confirm storage. |
| Grok | Stateless Responses | [Default routing is global](https://docs.grok.com/developers/advanced-api-usage/regions). The US endpoint limits eligible models. Confirm storage separately. |
| DeepSeek | Chat Completions | Obtain written confirmation of the direct API's inference, logging and storage locations. No location assumed. |
| Mistral | Chat Completions | [Global, EU and US endpoints](https://docs.mistral.ai/inference/regional-inference) differ in model availability and processing commitments. Confirm storage. |
| Meta Muse | Chat Completions | Confirm the direct route with Meta. Its [subprocessor list](https://dev.meta.ai/legal/subprocessors) alone cannot identify the serving location. [Written gateway authorization](https://dev.meta.ai/legal/terms-of-service) is required. |

For each contracted entry, record the supplier and channel, endpoint,
model ID, operation, processing and storage locations, retention, supporting
terms and dated customer approval. Include any permitted fallback destination.
Keep unknown or unapproved routes out of the managed offer. A missing
required entry blocks full-catalog checkout. Recheck changes before switching
traffic. For example, [Muse on Google Cloud](https://docs.cloud.google.com/gemini/platform/models/partner-models/meta)
uses global stateless Responses and cannot silently replace direct Meta Chat.

## Worked example with OpenAI

Assume OpenAI has approved shared stateless use. An organization
owner creates the initial [Admin API key](https://developers.openai.com/api/docs/guides/admin-apis)
in the platform dashboard. The provisioning process can then do the following
before the customer sends traffic.

1. [Create a project](https://developers.openai.com/api/reference/resources/admin/subresources/organization/subresources/projects/methods/create)
   with `POST /v1/organization/projects` under Wyrd's organization for
   production traffic. Save the upstream project ID and restrict
   available models and spending as supported.
2. [Create a project service account](https://developers.openai.com/api/reference/resources/admin/subresources/organization/subresources/projects/subresources/service_accounts/methods/create)
   with `POST /v1/organization/projects/{project_id}/service_accounts`. By
   default OpenAI returns the new service account and its inference key.
   Protect the secret immediately and retain the resource IDs for rotation.
   Restrict access and verify effective permissions before activation.
3. Bind this project to an operator-controlled deployment. Authorize two
   funded workspaces for the same stateless model. Each sees its own usage
   and balance. Revoking access for one leaves the other working without
   rotating the key. Neither workspace receives the key.
4. On an ambiguous response or interruption, reconcile by upstream identity
   before retrying. If a one-time secret was lost, revoke the unusable
   credential before replacing it. For planned rotation, prepare and verify
   the replacement, switch new admissions together and retire the old key.

For example, 1,000 signups using this approved deployment require zero
additional supplier keys. A dedicated project is an exception for isolation
or contract requirements. Check [project limits](https://help.openai.com/en/articles/9186755-managing-projects-in-the-api-platform)
before offering that option.

## What each supplier can automate

| Supplier | Wyrd operator action | Provisioning after setup |
|---|---|---|
| OpenAI | Enable organization administration and supplier billing. | Project and service-account APIs above. [Federation](https://developers.openai.com/api/docs/guides/api-keys) is an alternative where supported. |
| Anthropic | Obtain the required approval and set up a Claude Console organization. | [Admin API](https://platform.claude.com/docs/en/manage-claude/admin-api) can manage workspaces and existing keys but cannot create keys. Pre-create a workspace key or evaluate [workload identity federation](https://platform.claude.com/docs/en/manage-claude/workload-identity-federation) for short-lived credentials. |
| Gemini | Enable billing and the API in a Wyrd-owned Google Cloud project. Grant the provisioning identity the required IAM permissions. | Use a [service-account-bound authorization key](https://ai.google.dev/gemini-api/docs/api-key) through AI Studio or the [documented Google Cloud creation flow](https://docs.cloud.google.com/docs/authentication/api-keys). Confirm project policy permits binding. |
| Vertex | Configure the approved Cloud project, location and IAM roles. | Prefer [application default credentials](https://cloud.google.com/vertex-ai/docs/authentication) with workload identity and background token renewal. No separate permanent vendor key is required for this approach. |
| Grok | Create a [management key](https://docs.grok.com/developers/management-api-guide) in the Wyrd team's console. | [Create a team API key](https://docs.grok.com/developers/rest-api-reference/management/auth) with `POST /auth/teams/{teamId}/api-keys`. Restrict models, endpoints and available limits. |
| Mistral | Request [Enterprise Admin API access](https://docs.mistral.ai/admin/admin-api) through sales and create the admin key. | The [beta key API](https://docs.mistral.ai/api/endpoint/beta/admin/api-keys) offers `POST /v1/admin/api-keys` for workspace keys. Confirm production eligibility and protect the one-time value. |
| DeepSeek | Fund the Wyrd platform account and [create a platform key](https://api-docs.deepseek.com/). | Plan for operator provisioning. No public key-creation API verified. Request partner automation and usage attribution. |
| Meta Muse | Obtain [express written gateway permission](https://dev.meta.ai/legal/terms-of-service) and set up the approved team. | [Dashboard keys](https://dev.meta.ai/docs/authentication) share team resources. No public creation API verified. Separate keys alone do not isolate files. |
| TypeSafe Jev | Fund the organization and [prepare organization keys](https://help.typesafe.ai/articles/8310295754-who-can-create-and-manage-api-keys). | No public creation API verified. TypeSafe documents no per-key spend limit or permission restrictions. Require Wyrd controls and confirm isolation with the supplier. |

This matrix describes supplier capabilities to qualify. Use automation
for initial setup, rotation and approved exceptions. If sharing is prohibited
or the operation can reach another customer's data, require a dedicated
scope with proven isolation or leave the route unavailable. A missing
contracted route blocks full-catalog acceptance.
