# Getting started · approved

[Interactive guide](index.html) · [Starter snapshot](wyrd-starter.zip) · [Light](verify.png) · [Dark](dark.png)

Offer three independent guides on first entry and from Home. Keep install and sign-in instructions expandable, let users skip to Home and show the complete file behind each short example. The [Logfire first trace](https://pydantic.dev/docs/logfire/get-started/first-trace/) informed the sequence of a short program, a command and an observable result.

The mock uses an example server and workspace. Its highlighted snippets and ZIP are design fixtures. They have not been executed against a live deployment. The shipped guide must use the current trusted server URL and workspace key, with no credentials in displayed commands, downloads or links.

## Acceptance for the UI refactor

The revised spec and implementation tasks must require all four rows below for each of Python, TypeScript and Rust. The UI rebuild is incomplete if any of the twelve paths fails.

| Journey | Evidence required from running the published example |
| --- | --- |
| [YAML verification](yaml.png) | Resolve the relative Verifier from the Service file. Declare and run it. The prohibited reply returns a failed verdict on the named requirement. The documented edit returns passed. Inspect both retained results for the correct Service and Verifier versions. |
| [Native verification](verify.png) | Author the rule and binding through each language's SDK. Verify the same fail and pass behavior and retained evidence. Neither path needs a model provider. |
| [Bifrost](table.png) | From a clean workspace, register the typed schema with the standalone Bifrost client, insert and flush one ticket, then query the matching ID and boolean. Repeat registration with the same schema. Retry only the bounded read while waiting for visibility. A previous row must never mask a dropped write. |
| [OpenTelemetry](telemetry.png) | Run each example in a fresh process with the saved login and deployment environment. Configure before first use. Rust also starts and shuts down the telemetry handle. After shutdown, read back the new span in the correct workspace with service, span name and environment. Confirm it is discoverable in Observe. Console output alone cannot prove export. |

Use the existing [example ownership and journey pattern](../../../../../../examples/README.md). Keep one runnable source per example and derive UI snippets, full-file copy and the ZIP from it, following the [docs source extraction pattern](../../../../../../docs/src/lib/landing.server.ts). Reuse [setup-check](../../../../../../examples/setup-check/) and [native authoring](../../../../../../examples/author-in-code/) where they fit. Keep the standalone table example independent of Service-bound writes.

In regular integration coverage, exercise the published install, login and run commands from clean extracted directories with matching release artifacts, WyrdTestServer and repository PostgreSQL. Use the existing language journeys, including the Rust example lane. No preinstalled developer credentials, hidden source-tree imports or external model calls. Use bounded readback against Bifrost. Verify expected data through the owning read surfaces. The browser journey covers language and authoring switches, copy actions, the actual download and the handoff to results. Match those files and commands to the artifacts exercised above. A successful build or rendered screenshot alone does not meet acceptance.
