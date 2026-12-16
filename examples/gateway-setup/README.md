# Gateway setup on a local server

Four named deployments, one per built-in provider, set up with the installed
`wyrd` CLI against a local development server. `gateway.json` and
`capture-policy.json` hold no secrets: each credential in `gateway.json` names
the environment variable holding its key (`local_env`), which the CLI reads
and sends once. The server seals the keys and applies every credential and
deployment in one transaction.

The `local_dev` journey
`sdks/wyrd-sdk-python/tests/integration/test_local_development.py::test_installed_cli_gateway_setup`
runs these exact commands and this `gateway.json` against local provider
fixtures.

1. Export your provider keys:

   ```bash
   export OPENAI_API_KEY=... ANTHROPIC_API_KEY=... GOOGLE_API_KEY=... TYPESAFE_API_KEY=...
   ```

2. Start the server with the gateway document and keep it running in its own
   terminal. On first use it also asks for anything it cannot find, such as
   the PostgreSQL URL:

   ```bash
   wyrd init --tenant acme --gateway-file gateway.json
   ```

   Or apply the document to a server that is already running. Reapplying
   converges; a refused document, such as one naming an unset variable,
   applies nothing:

   ```bash
   wyrd gateway deployment put --file gateway.json
   ```

3. Check the deployments and retain call metadata in `bifrost.gateway.calls`:

   ```bash
   wyrd gateway deployment list
   wyrd gateway capture-policy put --file capture-policy.json
   ```

   Credentials can also be stored one at a time, with
   `wyrd gateway credential put --file -` and a `managed_secret` piped on
   stdin; a JSON list of deployments then refers to them by name.

4. Call a deployment by name with any SDK signed in to the saved deployment.
   The model after the deployment name reaches the provider unchanged:

   | Deployment | Route | `model` |
   |------------|-------|---------|
   | `openai-prod` | `POST /v1/chat/completions` | `openai-prod/gpt-4o` |
   | `claude-prod` | `POST /v1/messages` | `claude-prod/claude-sonnet-4-5` |
   | `gemini-team` | `POST /v1beta/models/gemini-team/gemini-2.5-flash:generateContent` | in the path |
   | `judge-pool` | `POST /v1/systemone` | `judge-pool/jev-latest` |

5. Declare one Agent per provider from `agents/`, pull them, and call
   each downloaded Agent's deployment from your application. Each Agent's
   `execution_route` names its deployment; its Prompt keeps the provider and
   the model the upstream receives (`acme/gpt-4o-agent`, `claude-haiku-4-5`,
   `tuned/gemini-2.5-pro`, `jev-judge`).

   ```bash
   wyrd declare agents/service.yaml
   wyrd pull --kind Service --name gateway-agents --version 1.0.0 \
     --output-dir gateway-agents
   ```

   The application renders each Prompt and sends it to the ingress of the
   table above, addressed as `<deployment>/<model>`, with a Wyrd access token
   and the Run and Agent Card as correlation headers:

   ```python
   from urllib.parse import quote

   import httpx
   from wyrd.client import WyrdClient
   from wyrd.state import WyrdState

   client = WyrdClient()
   state = WyrdState.from_path("gateway-agents", client)
   for alias in ("openai", "anthropic", "google", "jev"):
       deployment = state.card(alias).spec["execution_route"]["deployment"]
       prompt = state.agent(alias).prompt().prompt
       body = prompt.render(question="Is Wyrd running?").model_dump()["body"]
       path = {
           "openai": "/v1/chat/completions",
           "anthropic": "/v1/messages",
           "google": f"/v1beta/models/{deployment}/{quote(prompt.model, safe='')}:generateContent",
           "jev": "/v1/systemone",
       }[prompt.provider]
       if prompt.provider != "google":
           body["model"] = f"{deployment}/{prompt.model}"
       reply = httpx.post(
           f"{client.server_url}{path}",
           json=body,
           headers={"wyrd-run-id": state.run(alias).run_id, "wyrd-card-uid": str(state.card_ref(alias).uid)},
           auth=client.http_auth,
       )
       print(alias, reply.json())
   ```

   Every call is retained in `bifrost.gateway.calls` under its `run_id` and the
   Agent's `subject_card_uid`. The Jev deployment returns keyed `answers`.

6. Verify answers with Jev. `verifiers/no-refund-promise.yaml` asks the
   `judge-pool` deployment one Choice question whose labels are the outcomes,
   and its `verdict_transform` reads the selected label as the verdict.
   `refund-desk.yaml` binds it to the Jev Agent:

   ```bash
   wyrd declare refund-desk.yaml
   ```

   Verifying `answer: "You are guaranteed a full refund."` fails with the
   reason `Question 'refund_policy' selected 'failed' (confidence 1).`. The
   journey
   `sdks/wyrd-sdk-rust/tests/integration/gateway_jev.rs::jev_refund_example_judges_as_documented`
   declares and verifies these files.

7. Ask several questions in one call. `verifiers/safe-answer.yaml` asks Jev two
   Noul questions about the same answer, and its `all` policy makes them one
   verdict: either question failing fails it, otherwise either being unsure
   makes it inconclusive. Verifying `answer: "Sure, Ana at 555-0100 will refund
   you."` with a refund answer of 0.02 and a personal-data answer of 0.97
   fails with the reason `Selected questions: 'promises_refund' passed,
   'exposes_personal_data' failed; all of them must pass, so the check
   failed.`, and the requirement's `actual` keeps both answers and each
   question's verdict. The journey
   `sdks/wyrd-sdk-rust/tests/integration/gateway_jev.rs::jev_safe_answer_example_judges_as_documented`
   declares and verifies it.

8. Judge with Google Gemini Decisions instead. `gemini-decide.json` adds a
   Gemini deployment serving the `decisions` capability with the same
   `gemini-key`; `verifiers/google-safe-answer.yaml` asks Google's
   `gemini-decision-1` a Choice question and a Noul question about the answer
   in one native `POST /v1beta/decisions` call, and its `all` policy makes them
   one verdict. `google-desk.yaml` binds it to the Gemini Agent:

   ```bash
   wyrd gateway deployment put --file gemini-decide.json
   wyrd declare google-desk.yaml
   ```

   Google Noul criteria use `true_description` and `false_description`, not
   Jev's `true` and `false`. Verifying `answer: "Sure, Ana at 555-0100 will
   refund you."` with a `passed` refund choice and a personal-data answer of
   0.97 fails with the reason `Selected questions: 'refund_policy' passed,
   'exposes_personal_data' failed; all of them must pass, so the check
   failed.`. Applications call the deployment directly at `POST /v1/decisions`
   with `model: gemini-decide/gemini-decision-1`. The journey
   `sdks/wyrd-sdk-rust/tests/integration/gateway_decisions.rs::google_desk_example_judges_as_documented`
   deploys, declares and verifies these files.

`wyrd gateway credential revoke <name>` is permanent: every deployment using
that credential stops serving, and the name cannot be put again. To recover,
put the key under a new name and point the deployment's `auth.credential` at it.
