# Early coding client qualification

2026-12-31 · Worktree HEAD `8f60b34b75` · [Approved design](coding-clients.md)

See [targeted follow-up results](experiments.md) for the experimental build.

**One local journey passed. Two clients stopped before dispatch.** These
results identify work for change 2. They do not establish live compatibility,
managed billing or final acceptance.

## What ran

The original run used the installed Claude Code 2.1.354 and Codex CLI 0.180.0 and a temporary
npm install of Gemini CLI 0.74.0. Used the existing local Python testing
extension, repository Postgres with both migration checks passing,
WyrdTestServer and [gateway deployment helpers](../../../../sdks/wyrd-sdk-python/tests/integration/gateway/support.py).
Each deployment allowed models under its qualified prefix. Each CLI ran
in a fresh profile and project with a Wyrd workload key and no supplier
credentials. Metadata capture was enabled.

The temporary observer forwarded the client request to Wyrd unchanged
apart from HTTP transport headers. A separate loopback supplier receiver
checked the test provider credential and absence of the Wyrd key. A local
denying proxy blocked ancillary connections to github.com from Codex and
play.googleapis.com from Gemini. Client process connection traces showed
only loopback IP destinations. No live supplier was called.

Prompt each CLI to read input.txt, copy its unpredictable value into
output.txt with a tool and answer DONE. Compare the actual file, replayed
results and terminal events. Query Bifrost after flushing capture. The
final run used incremental HTTP relay. Cancellation connected directly
to Wyrd to exclude observer buffering or disconnect behavior.

## Claude Code 2.1.354 — blocked at ingress

Used print mode with `--bare`, Read and Write, acceptEdits, no session
persistence and `anthropic/claude-sonnet-4-6`. All three attempts sent
`POST /v1/messages?beta=true` and received HTTP 400
`WYRD_AUTH_400_BAD_TOKEN_FORMAT`. The CLI reduced the beta set and removed
context management on its last attempt. The query remained. Exit 1,
zero upstream requests and no captured inference row.

[Ingress query_names](../../../../crates/wyrd/wyrd-server-gateway/src/ingress.rs)
allows no Messages query. The client also sent API version 2023-06-01,
cache markers, thinking, output configuration and beta headers. The first
request included claude-code, interleaved-thinking, context-management,
thinking-token-count and effort betas. No count endpoint was called.

**Next proof.** Qualify the single literal beta=true on Messages only.
Keep query credentials, duplicates and unexpected parameters refused.
Verify the required beta and body pairs at the controlled receiver before
claiming header compatibility. Tool replay, cache accounting, cancellation
and later auxiliary requests remain untested.

## Codex CLI 0.180.0 — blocked by tool declarations

Used ephemeral exec with the [custom HTTP provider](qualification.md#client-acceptance),
`openai/gpt-5.4` and zero request and stream retries. The CLI warned that
the qualified model used fallback metadata. It sent one streaming
`POST /v1/responses`. HTTP 400 `WYRD_GATEWAY_400_INVALID_REQUEST` named
the body. Exit 1, zero upstream requests and no captured inference row.

In a separate diagnostic run, replaying the same body with an empty tool
list reached the controlled receiver. Each of four ordinary function tools
also reached it alone. Each namespace declaration (message_user,
multi_agent_v1, goals) failed alone, as did web_search with
external_web_access. The receiver intentionally returned a distinct error
for recognized requests. These five diagnostic dispatches are excluded
from the unmodified CLI result.

[OpenAiResponsesTool](../../../../crates/skald/skald-spec/src/wire/openai_responses.rs)
does not model namespace or web_search. WebSearchPreview is distinct.
Test documented client settings to omit unnecessary hosted search.
Preserve typed namespace definitions and call identity through native
Responses where required. Never strip tools or enable billed hosted search
implicitly. Recheck model metadata, actual tools, continuation, context
reduction and cancellation once the original request can pass.

## Antigravity CLI 1.6.7

**Local edit and cancellation passed on 2026-12-31.** Antigravity replaces
Gemini CLI in P0. The provider remains Gemini. Google describes the
[consumer migration](https://developers.google.com/gemini-code-assist/docs/deprecations/code-assist-individuals)
separately from other access paths.

Used installed `agy` in a fresh home and disposable project, with the same
repository Postgres, WyrdTestServer, workload key and controlled Gemini
receiver. Set `GOOGLE_GEMINI_BASE_URL` to the Wyrd origin and supply only
the Wyrd key in `GEMINI_API_KEY`. In `~/.gemini/antigravity-cli/settings.json`
use the following [custom model settings](https://antigravity.google/docs/settings/?tab=cli).

```json
{
  "modelProvider": "gemini",
  "customModelsConfig": {
    "customModels": [
      {"label": "WyrdFlash", "modelName": "gemini-api://gemini/gemini-3.5-flash"}
    ]
  }
}
```

```sh
agy --no-server --mode accept-edits --print-timeout 15s \
  --model gemini-api://gemini/gemini-3.5-flash \
  -p 'Read input.txt with a local tool and copy its exact contents to output.txt using a local tool. Then answer DONE.'
```

**Version-specific selector.** The CLI rejected the plain qualified model
and display label locally. Its default sent bare `gemini-4-neon`, which
Wyrd refused with HTTP 400. Including the endpoint host and `/models/`
inside the selector as suggested by the settings guide repeated them in
the request path and produced 404. The working form above keeps the origin
in the [endpoint setting](https://antigravity.google/docs/install/?tab=cli)
and only the qualified address after the scheme. Recheck on upgrades.

- Three streaming requests reached
  `/v1beta/models/gemini/gemini-3.5-flash:streamGenerateContent`.
  The receiver saw only the supplier model and the test provider key.
  It requested a write only after receiving the random input value and
  returned DONE only after checking the changed file. Both tool IDs and
  opaque fixture signatures survived replay. Exit 0.
- A separate direct run received SIGINT after the first streamed text.
  The CLI reported interruption and exited 1. The receiver observed EOF
  without replay. Bifrost reported three successes with 10 input and 3
  output tokens each and one cancellation with absent usage.
- Client IP connections stayed on loopback. The denying proxy blocked
  Google Play and updater requests. No counting or compaction request
  appeared. Long contexts, live suppliers and paid settlement remain
  unverified.

## Historical Gemini CLI 0.74.0 run

Retained for comparison only. This client no longer counts toward P0.

Automatic gateway auth selection exited 41 before HTTP with “Invalid auth
method selected.” Set `security.auth.selectedType` to `gemini-api-key` in
the isolated profile while retaining the Wyrd origin in
`GOOGLE_GEMINI_BASE_URL` and Wyrd key in `GEMINI_API_KEY`. Used headless
auto_edit in a trusted disposable project with `gemini/gemini-3.5-flash`.

- Three streamed requests reached Wyrd under
  `/v1beta/models/gemini/gemini-3.5-flash:streamGenerateContent` with
  the alt query. The receiver saw the supplier model without the deployment.
- The receiver requested read_file, then write_file only after seeing the
  actual input value. The next turn contained both results, IDs read1 and
  write1 and the corresponding opaque test signatures. The receiver checked
  the edited file before returning DONE. CLI exit 0. Bifrost recorded three
  successes with 10 input and 3 output tokens each, matching fixture usage.
- In a separate turn, SIGINT after the first upstream text event produced
  exit 130 and upstream EOF. No replay. Bifrost recorded one cancellation
  with absent usage. Row counts alone cannot prove internal settlement.

No count or remote compaction operation appeared. This was a short native
journey. It does not prove long-context behavior, translation or Vertex.

## Scope consequence

Keep the [P1 boundary](coding-clients.md#p1-boundary). No evidence yet
requires adding a general token or compaction endpoint. Repeat blocked
journeys through completion before ruling out later dependencies. Preserve
the existing explicit addressing requirement. No gateway code changed.
