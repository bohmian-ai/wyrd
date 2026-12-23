---
title: Verifier Card
description: Fields, input slots, steps, checks, operators, references, citations, and refusals of a Verifier spec.
pillar: wyrd
section: Reference
order: 1
---

A Verifier spec declares the evidence a caller sends, the steps that prepare it, and the requirements that judge it. Every object refuses keys it does not define.

```yaml
apiVersion: wyrd/v1
kind: Verifier
metadata: {name: follows-policy, version: 1.0.0, space: support}
spec:
  description: A refund decision letter follows the refund policy.
  inputs: {letter: {type: media, formats: [markdown]}}
  steps: [{id: read-letter, action: {kind: extract, from: inputs.letter}}]
  requirements: [{id: follows-policy, statement: "...", check: {kind: agent, agent: ./policy-judge.yaml}}]
  decide: all
```

## Spec fields

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `description` | string | none | One sentence shown with results |
| `inputs` | map of slot name to [input slot](#input-slots) | `{}` | The named evidence a caller sends |
| `steps` | list of [steps](#steps) | `[]` | Work that prepares evidence before requirements run |
| `requirements` | list of [requirements](#requirements) | `[]` | What must be true; each has one check |
| `decide` | [`all` or `{pass_rate: {threshold}}`](#decide) | `all` | How requirement outcomes become the verdict |
| `context_capture` | `full`, `hash`, or `redact` | `full` | How a check's `actual` value is stored: as extracted, as its SHA-256 hex digest, or omitted |

Step and requirement `id`s share one namespace.

## Input slots

A caller fills a slot by name; steps and checks read it as `inputs.<slot>`. A slot the caller omits is missing evidence, never `null`: every check that needs it, including an `is_null` assertion or a step `when` that reads it, is `inconclusive`, while checks that do not need it still run. Slots have no `required` field. To accept `null`, supply it and let the slot's `schema` admit it.

| `type` | Extra fields | Accepts |
| --- | --- | --- |
| `json` | `schema` (JSON Schema, optional) | Any JSON value, checked against `schema` when set |
| `media` | `formats` (required), `max_bytes` | A file in one of `formats`, no larger than `max_bytes` |
| `trace` | none | The run's trace spans |
| `samples` | `features` (required) | Feature values over a window, for drift checks |

A `json` or `media` slot may set `deferred: true`: its value is not passed when the execution starts but published later for a pull request's head commit, as in [Publish CI results to a pull request](/build-and-verify/verify/publish-deferred-evidence/). Checks and steps that read a deferred slot wait for it while the rest run; the execution reports `waiting` with the slot names, resumes when the evidence is published, and ends `timed_out` if it never is. A Verifier with a deferred slot is queued only: `verify` refuses it.

A group Verifier slot is a source string instead of an object: `verifiers.<name>.inputs.<slot>` or `verifiers.<name>.requirements.<rid>.outcome`. It holds one value per source execution, in order.

Media formats: `png`, `jpeg`, `gif`, `webp`, `pdf`, `text`, `markdown`, `csv`, `json`, `html`, `docx`, `xlsx`, `pptx`, `doc`, `xls`, `ppt`, `tar_gz`, `zip`.

## Steps

A step's result is `steps.<id>.output`.

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `id` | string | required | Name used in references |
| `action` | [action](#actions) | required | What the step does |
| `depends_on` | list of step ids | `[]` | Steps that must finish first |
| `when` | `{path, operator, expected}` | none | Run only if this holds; otherwise the step is skipped and its requirements are `not_applicable` |
| `requirements` | list of [requirements](#requirements) | `[]` | Checked against this step's output, right after it |
| `timeout_seconds` | integer above 0 | none | Time limit for one attempt |
| `retries` | 0 to 5 | `0` | Attempts after the first |

### Actions

When to use each kind is in [Steps and checks](/understand/how-verification-works/#steps-and-checks).

| `kind` | Fields | Output |
| --- | --- | --- |
| `extract` | `from`: a `media` slot | The file's text and structure, in the shape [Extraction output](/reference/extraction-output/) gives for its format |
| `extract` | `extractor: pull_request` | The pinned source of the pull request the execution was queued for, described below |
| `agent` | `agent`, `inputs`, `workspace` | The Agent's response, shaped by its Prompt `response_format` |
| `code` | `runtime` (`python`, default), `entrypoint`, `source`, `inputs` | The function's return value, as JSON |
| `approval` | `message` | The decision receipt: `{approval_id, status, actor_id, decided_at, reason}`, `status` `approved` or `rejected` |

- `extract` reads `pdf`, `text`, `markdown`, `csv`, `json`, `html`, `docx`, `xlsx`, and `pptx`, choosing the extractor by format.
- `agent` is a path such as `./reader.yaml` or a CardRef. `inputs` maps each Prompt placeholder to a reference; a placeholder takes text, so a `media` slot goes through `extract` first. `workspace` maps paths under `/inputs/` to a reference such as `inputs.policy`, or to `{artifact: {card: {kind: Artifact, name, version}, path}}`, which mounts one file, a directory, or (without `path`) every file of an uploaded Artifact version, unchanged and pinned with the Verifier. Tools are in [Agent tools and authorization](/reference/agent-tools-and-authorization/).
- `extract` with `extractor: pull_request` takes no `from`. It runs only in an execution queued by a [Repository's](/build-and-verify/declare/declare-a-repository/) `pull_request` Trigger, so a Verifier holding it is queued-only: verifying it directly is refused with `WYRD_VERIFICATION_422_INPUT_UNSUPPORTED` before any step runs. Its output is JSON with `format`, `pr` (number, title, body, `base`, `head`, `merge_base`), `review` (`mode`, `comparison_base`, `previous` execution, `fallback_reason`, and the whole pull request as `full_pr`), `changes` (the reviewed range), and `context` (related code with its `omissions`). `changes` and `review.full_pr` are each `{base, head, files}`; every entry in `files` is `{path, previous_path, status, before, after, hunks}`, with `status` one of `added`, `modified`, `deleted`, `renamed` or `type_changed`. `before` is `null` for an added file and `after` is `null` for a deleted one; otherwise a side is `{kind: text, blob, text}`, `{kind: binary, blob}`, `{kind: unavailable, blob, limit_bytes}` or `{kind: excluded, blob, reason}`. The first review, or one after a policy change or when the previous head was rewritten or is unavailable, is `full`, naming why in `fallback_reason` (`first_review`, `policy_changed`, `history_rewritten`, `history_unavailable`); later ones review only the commits since the last execution that extracted source. Pass it to an Agent through `inputs` or `workspace`, for example `workspace: {/inputs/pr.json: steps.pr.output}`. Wyrd never checks out the repository. A binary file, a file over 1 MiB, a symlink, a submodule and vendored or generated files are carried by blob id with `kind` `binary`, `unavailable` or `excluded` instead of text; a changed file GitHub cannot serve fails the step, and an empty change is never a pass. `changes.files` is empty when nothing changed since the previous review, so assert on it rather than on `changes`: `check: {kind: assert, path: steps.pr.output.changes.files, operator: is_non_empty}`. Read the output with `GET /v1/tenants/{tenantKey}/verification/executions/{id}/details`, or the MCP tool `verification.get_execution_details`.
- `approval` waits for a person, as in [Approve a pull request](/build-and-verify/verify/approve-a-pull-request/). Each step, fanout item and repeat iteration it reaches is one occurrence with its own `approval_id`, listed in the execution's `approvals` with `step_id`, `item`, `iteration`, `message` and `status` (`pending`, `approved`, `rejected` or `expired`). Steps that do not depend on it keep running; the execution reports `waiting` while an occurrence is pending and continues under the same ID once it is decided. It has no deadline of its own: when the execution ends or times out, an undecided occurrence is `expired` with no actor. Deciding needs `verifier:approve` on the Verifier and read access to its subject. Completing the step proves nothing; require approval explicitly with `check: {kind: assert, path: steps.<id>.output.status, operator: equals, expected: approved}`, which a rejection fails. A Verifier with an approval step is queued-only: `verify` refuses it.
- `code` calls the function `entrypoint` with `inputs` as keyword arguments. `source` is `{inline: "<python>"}` or `{artifact: {card, path?}}`, where `card` names an Artifact Card.

## Requirements

A requirement ends `passed`, `failed`, `inconclusive`, or `not_applicable`.

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | Name in results and in `steps.<id>.requirements.<rid>` |
| `statement` | string | The claim, as a reader sees it in results |
| `check` | [check](#checks) | How the claim is decided |

### Checks

When to use each kind is in [Steps and checks](/understand/how-verification-works/#steps-and-checks).

| `kind` | Fields | Decides by |
| --- | --- | --- |
| `assert` | `path` or `each`, `operator`, `expected` | Comparing a value; `each` with `[*]` requires every item to pass |
| `trace` | `on`, `span_selector`, `operator`, `expected` | Comparing values selected from trace spans |
| `agent` | `agent`, `inputs`, `workspace`, optional `verdict_transform`, optional `citations_required` (default `false`) | An Agent, with its declared tools and optional workspace as in a step, whose Prompt `response_format` is `verdict` or a closed [verdict](#verdicts-and-citations) schema, or whose Jev `system_one` or Google `decisions` answer a [`verdict_transform`](#decision-answers) reads |
| `code` | `runtime`, `source`, `entrypoint`, `inputs`, optional `response_format` | A Python function that returns a verdict |
| `drift` | `on`, `method`, `signal`, `condition`, `profile` | Comparing a window of samples with a baseline |

A `trace` check reads every retained span with the trace ID from `bifrost.traces.spans`, as the executing account, ordered by start time then span ID, up to 10,000 spans. A larger trace, a refused or failed query, a timed-out read, an undecodable span, or an input with no trace makes it `inconclusive`. A trace with no visible span is `inconclusive` under `verify`; in a queued execution, each attempt before the last ends with error code `evidence_unavailable` and status `retrying` (3 attempts, 30 s then 60 s apart), and the last is `inconclusive`. [Trace evidence](/understand/how-verification-works/#trace-evidence) explains the behavior.

A `drift` check judges a scheduled window of `samples`. A Verifier with a `samples` slot or a `drift` check has only those, and is bound with a `schedule` Trigger and no `inputs`. `condition` is `Statistical`. A feature drifts when its score exceeds the threshold, and the requirement fails if any feature drifted; a window with no samples in a slot is `inconclusive`.

| `method` | Scores | `profile` |
| --- | --- | --- |
| `Psi` | How far each feature's distribution moved from a baseline Data Card named by `signal.baseline_ref` | `binning_strategy` (`EqualWidth` or `Quantile`, 2 to 1000 bins) and `threshold`: `Fixed { value }`, or `ChiSquare { alpha }` / `Normal { alpha }` |
| `Spc` | Control-chart signals on numeric features against a baseline | `{ sample_size }`, at least 2 |
| `Custom` | One metric's mean against a fixed limit, with `signal: { kind: Metric, name }` | `{ metric_name, baseline_value, alert_threshold }`, `metric_name` equal to the signal's name. No baseline |

The server fits a `Psi` or `Spc` baseline after declaration. Its state is the Verifier's `status.verification.baseline.state`: `pending`, `building`, `ready`, or `failed` with `baseline.error`. A window judged before `ready` is `inconclusive`.

## Comparison operators

`assert`, `trace`, and `when` take an operator: its name, such as `operator: not_contains`, or `{kind: <name>, ...}` when it takes parameters.

| Group | Operators |
| --- | --- |
| Comparison | `equals`, `not_equals`, `greater_than`, `greater_than_or_equals`, `less_than`, `less_than_or_equals`, `is_positive`, `is_negative`, `is_zero` |
| String | `contains`, `not_contains`, `contains_ignore_case`, `starts_with`, `ends_with`, `is_email`, `is_url`, `is_uuid`, `is_ipv4`, `is_ipv6`, `is_json` |
| Collection | `in`, `not_in`, `is_subset`, `is_superset`, `is_disjoint`, `all_of`, `any_of`, `none_of`, `is_empty`, `is_non_empty`, `unique_values` |
| Type | `is_truthy`, `is_falsy`, `is_null`, `is_not_null`, `is_string`, `is_number`, `is_boolean`, `is_object` |

Operators with parameters:

| `kind` | Parameters |
| --- | --- |
| `in_range`, `not_in_range` | `min`, `max`, `inclusive` |
| `approximately_equals`, `within_abs_tolerance` | `tolerance` |
| `within_pct_tolerance` | `pct` |
| `within_std_dev` | `sigma`, `mean`, `std_dev` |
| `between_percentiles` | `lower_pct`, `upper_pct` |
| `divergence_less_than` | `metric` (`kl`, `js`, `wasserstein`), `threshold` |
| `cosine_similarity_at_least` | `threshold` |
| `matches_regex`, `not_matches_regex` | `pattern` |
| `has_min_length` | `min` |
| `has_max_length` | `max` |
| `length` | `expected` |
| `length_greater_than` | `min` |
| `length_less_than` | `max` |
| `is_type` | `expected` (`null`, `bool`, `number`, `string`, `array`, `object`) |

```yaml
check: {kind: assert, path: inputs.refund.amount, operator: {kind: in_range, min: 0, max: 100, inclusive: true}}
```

## References

Every `path`, `each`, `from`, `on`, and `inputs` value is a reference.

| Reference | Reads |
| --- | --- |
| `inputs.<slot>` | An input slot's value |
| `steps.<id>.output` | A step's output |
| `steps.<id>.status` | A step's final status |
| `steps.<id>.requirements.<rid>.outcome` | The outcome of a step's requirement |
| `steps.<id>.requirements.<rid>.reason` | The reason of a step's requirement |
| `requirement.id`, `requirement.statement` | The requirement being checked |

Inputs and step outputs take child selectors: `.field`, `[0]`, and `[*]`. `[*]` is allowed only in an `assert` check's `each`.

## Verdicts and citations

An `agent` or `code` check returns a verdict:

```json
{
  "outcome": "passed",
  "reason": "The 40 dollar refund is approved within 30 days.",
  "citations": [{"slot": "letter", "locator": {"lines": {"start": 3, "end": 4}}}]
}
```

`outcome` is `passed`, `failed`, or `inconclusive`. Each citation names an input `slot` and, optionally, one `locator`; a citation without one, `null` in a model's answer, cites the whole source. A citation may also carry `quote`, the highlighted passage: at most 1,000 characters copied exactly from that location, or from the whole source without a `locator`. It is accepted only when it occurs there exactly once, and a citation without one, `null` in a model's answer, highlights nothing. Locators:

| Locator | For |
| --- | --- |
| `{page: n}` | PDF pages, counted from 1 |
| `{slide: n}` | PPTX slides |
| `{lines: {start, end}}` | Text, Markdown, HTML, CSV |
| `{json_pointer: "/path"}` | JSON inputs and DOCX or XLSX extraction output |
| `{region: {page, x, y, width, height}}` | A rectangle on a page, in page coordinates, or in pixels on an image |

A citation names the original slot, the `attachment_<n>` slot a fixed workspace file reports in `sources`, or `pull_request`, never an extract step or `/work` file. `pull_request` is the original source of a successful `extract` with `extractor: pull_request`: every value derived from that step's output reaches it, and its `json_pointer` locators resolve against that execution's extraction, such as `{"slot": "pull_request", "locator": {"json_pointer": "/pr/head/sha"}}`. A Verifier using that extractor cannot declare an input named `pull_request`. With `response_format: verdict`, an Agent check's model may cite only the bare slots its inputs and workspace reach, such as `answer`, never `inputs.answer`. An Agent check with `response_format: verdict`, a `workspace`, and `fs.read` or `fs.search` cites what its tools read by reference instead: such an item of the model's `citations` is `{"reference": "<id>", "quote": <text or null>}`, an ID its own `fs.read` or `fs.search` returned in `view: evidence` during that attempt ([evidence view](/reference/agent-tools-and-authorization/#evidence-view)), with an optional `quote` from that passage. A source bound into the check's own Prompt is still cited directly, as `{slot, locator, quote}`. Wyrd resolves each reference to its canonical `{slot, locator}` citation, keeping the `quote`, before validation, so the recorded verdict and `rejected_citations` hold canonical citations, never references. A reference the attempt's tools did not return, such as an invented, expired, or another attempt's ID, makes the requirement `inconclusive` once the Agent's turns are spent. A Prompt whose `response_format` is a raw JSON Schema keeps the citation shape it declares, even with these tools. A valid verdict keeps its outcome, including a `passed` verdict with no citations. Each citation is checked on its own. One naming a slot the check does not reach, or a location its evidence does not have, is not accepted. A quote that is empty, too long, absent from its location, or repeated there is not accepted either. While the Agent has turns left in `run_config.max_iterations`, Wyrd returns one message listing every citation that was not accepted, by position and reason, and the model answers again; the message never repeats a reference, a quote, or evidence text. A citation still not accepted on the Agent's last turn appears in the requirement's `rejected_citations` as `{citation, reason}`, and the verdict is kept. An Agent check with `citations_required: true` needs at least one citation and every citation it supplied accepted: otherwise the requirement is `inconclusive` whatever its outcome, with a reason starting `invalid citation:`. `citations_required` cannot be set beside `verdict_transform`. An evidence read that fails for now leaves the requirement `inconclusive`; it never counts as a rejected citation. For JSON pointers into extracted files, see [Extraction output](/reference/extraction-output/#citations).

### Custom data

`response_format: verdict` (or `{kind: verdict}`) asks for exactly the verdict above. `{kind: verdict, data: <JSON Schema>}` also requires a `data` object matching that object schema, written in JSON Schema 2020-12 (omit `$schema` or declare 2020-12) and without a root `$id`. An Agent declares it on its Prompt; a `code` check declares it on the check, beside `entrypoint`, and returns `data` in its verdict. Without a `data` schema, a verdict must not carry `data`.

### Decision answers

A Jev `system_one` Prompt or a Google `decisions` Prompt answers fixed questions instead of a verdict, in one provider call. An Agent check reads its answers through `verdict_transform`, which only checks take, never steps; the Prompt keeps no `response_format`:

| `kind` | Fields | Reads | Outcome |
| --- | --- | --- | --- |
| `choice` | `question`, optional `outcomes` | A `choice` question | The selected label, which must be `passed`, `failed`, or `inconclusive`; `outcomes` instead maps every declared label to one of them |
| `probability` | `question`, `expected`, `pass_at`, `fail_at` | A `noul` question | With `q` the probability of `expected`: `passed` when `q >= pass_at`, `failed` when `q <= fail_at`, else `inconclusive`; `0 <= fail_at < pass_at <= 1` |
| `score` | `question`, `operator`, `expected` | A `score` question | `passed` when the score compares true with a scalar [operator](#comparison-operators), else `failed` |
| `all` | `transforms`: one or more `choice`, `probability`, or `score` policies, each selecting a different question | The selected questions of the one answer | `failed` if any selected question fails; otherwise `inconclusive` if any is inconclusive; otherwise `passed` |

```yaml
check:
  kind: agent
  agent: ./refund-judge.yaml   # a Jev system_one or Google decisions Prompt with a choice question refund_policy
  inputs: {answer: inputs.answer}
  verdict_transform: {kind: choice, question: refund_policy}
```

The reason states the selected answer and the policy, such as `Question 'refund_policy' selected 'failed' (confidence 1).`. The verdict has no citations, and the requirement's `actual` is the selected native answer, retained under `context_capture`. A missing answer, an answer of another form, an undeclared label, or a value outside its range makes the requirement `inconclusive` with the reason.

An `all` policy asks once and gives one verdict. Its reason names each selected question's outcome, such as `Selected questions: 'promises_refund' passed, 'exposes_personal_data' failed; all of them must pass, so the check failed.`, and its `actual` is `{answers, verdicts}`: each selected native answer and each question's `outcome` and `reason`, by question key. Unselected answers do not count. Every selected answer is checked before the outcome is decided, so an unusable one makes the requirement `inconclusive` even beside a failed one. An `all` policy does not nest. Google answers also carry a `confidence`, kept in `actual`; it does not change the outcome. A Google safety refusal or other provider error makes the requirement `inconclusive` with the provider's error code. [Gateway setup](https://github.com/bohmian-ai/wyrd/tree/main/examples/gateway-setup) has runnable Jev and Google examples.

An Agent step's Prompt may instead declare `response_format: code_review`, the standard code review report Wyrd renders on a pull request's Check and review; it takes no `data`. See [Review a pull request](/build-and-verify/verify/review-a-pull-request/).

The server validates the whole verdict against the declared schema. Data must fit both limits, inclusive:

| Limit | Bound |
| --- | --- |
| Size | 65,536 bytes of compact UTF-8 JSON |
| Depth | 16 containers; the root object is one, each nested object or array adds one |

An Agent answer that fails its schema is returned to the model with a correction, and each correction spends one of the Agent's `max_iterations`. An answer still invalid on the last iteration, or a provider refusal, which is never corrected, makes the requirement `inconclusive` with `WYRD_AGENT_422_STRUCTURED_INVALID` in its reason. A `code` check's verdict is never corrected. A verdict that fails its schema or a limit makes the requirement `inconclusive` with no `data`; the reason names the location or limit, never the content. Accepted data is the requirement result's `data`, on step and Verifier requirements alike, and is kept with the rest of the result.

## Decide

| Value | Verdict |
| --- | --- |
| `all` | `failed` if any requirement fails; otherwise `inconclusive` if any is inconclusive; otherwise `passed` |
| `{pass_rate: {threshold}}` | `passed` when the passed share of applicable requirements, inconclusive ones included in the count, reaches `threshold`; `threshold` is above 0 and at most 1 |

`not_applicable` requirements are excluded. With no applicable requirement, the verdict is `inconclusive`.

## Rejections

| Code | Raised when |
| --- | --- |
| `WYRD_LOADER_400_INVALID_ENVELOPE` | `wyrd declare` refused the Card tree; each problem is one entry in `details.diagnostics` with its own code |
| `WYRD_REGISTRY_400_INVALID_CARD_SPEC` | The server refused a registered spec whose field is unknown, missing, or has the wrong type |
| `WYRD_SPEC_400_VALIDATION` | A rule fails; its `rule` and `path` are in `details`, or in a `wyrd declare` diagnostic's `context` |

Common `rule` values in `WYRD_SPEC_400_VALIDATION`:

| `rule` | Cause |
| --- | --- |
| `unknown_reference` | A reference names an input, step, or requirement that does not exist |
| `duplicate_id` | Two steps or requirements share an `id` |
| `graph` | `depends_on` forms a cycle |
| `media_as_text` | A `media` slot is bound to an Agent text placeholder |
| `extract_source` | An `extract` step names both or neither of `from` and `extractor`, or `from` is not a whole `media` slot |
| `source_slot` | A Verifier with an `extract` step using `extractor: pull_request` declares an input named `pull_request` |
| `extract_format` | An `extract` step reads a slot with a format it cannot extract |
| `operator` | An operator's parameters are invalid, such as a bad regex |
| `step_budget` | `timeout_seconds` is 0 or `retries` is above 5 |
| `pass_rate` | `threshold` is not above 0 and at most 1 |
| `check_response_format` | A `code` check's `response_format` names an unknown format or an invalid `data` schema |
| `check_agent_schema` | A check Agent's Prompt cannot produce a verdict, or declares `data` without requiring an object |
| `verdict_transform` | A `verdict_transform` names an unknown or blank question, reads another question form, leaves a `choice` label unmapped, maps an undeclared one, or has invalid thresholds or a non-scalar operator; an `all` policy lists no policy or selects a question twice |
| `verdict_transform_prompt` | A `verdict_transform` judges with an Agent whose Prompt is neither a Jev `system_one` nor a Google `decisions` Prompt |
