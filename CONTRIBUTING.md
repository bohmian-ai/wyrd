# Contributing to Wyrd

## Welcome

Thanks for contributing to Wyrd. This guide covers the local setup, validation
commands, and review expectations for this repository.

## Table of Contents

- [Contributing to Wyrd](#contributing-to-wyrd)
  - [Welcome](#welcome)
  - [Table of Contents](#table-of-contents)
  - [Environment Setup](#environment-setup)
  - [Contributing Changes](#contributing-changes)
  - [Coding Conventions](#coding-conventions)
  - [Git](#git)

## Environment Setup

Wyrd uses a Rust workspace, a React Router frontend, and a Python SDK. Tooling is managed through `mise`.

```console
mise install
mise run check
```

If `mise install` fails, ensure mise itself is installed:
<https://mise.jdx.dev>.

### Local development stack

Run `mise run dev:full`. It runs the
[wyrd-example-py](https://github.com/bohmian-ai/wyrd-example-py) checkout
beside the current worktree, or beside the main Wyrd checkout when the current
worktree has none. Only the start of `dev:full` touches that checkout's Git
state:

- Absent: it clones `main` there with full history.
- On `main` with no staged, unstaged or untracked changes: it runs
  `git pull --ff-only origin main` and stops with an error if that fails, for
  example because `main` has diverged.
- Any other state (local changes, another branch or a detached `HEAD`): it
  says so and runs the checkout as-is, with no fetch or branch switch.

The path must be the root of a Git checkout; a `.git` file, as in a linked
worktree, works. A plain folder, even one inside another repository, is
refused. `dev:batch` and the other steps never update the checkout.

```console
mise run dev:full
# In a second shell
mise run dev:batch -- --requests 20
```

The app runs directly from that working tree, including uncommitted edits.
Setup builds this Wyrd checkout's production SDK and installs it with the
example's `pyproject.toml` dependencies in a virtual environment under
`target/dev`. It leaves the example's `.venv`, `vendor/` and `uv.lock`
alone. Deployment refreshes the app's local `.wyrd-bundle`.
When `scripts/experiments.py` is present, setup runs it once before starting
the app. Open the Experiment Card in the UI to compare Runs. `dev:batch`
only sends more workload requests.

The local dev stack starts:

- Example API: <http://127.0.0.1:8000/docs>
- Wyrd console and server: <http://localhost:8080> (health check: <http://localhost:8080/healthz>)
- Simulated billing: <http://127.0.0.1:8091>

All developer tasks live in `mise.toml`. There is no `Makefile` and no
`justfile`. Run `mise tasks` to list available commands.

### Simulated billing in `dev:full`

`dev:full` always starts a local billing authority (`target/debug/dev-billing`,
from `wyrd-testing`) on `127.0.0.1:8091` and configures the server to sell its
fixture plans. It drops any inherited `WYRD_BILLING_*` setting, stops the stack
when it cannot start, and never takes a payment. The plans and prices are
examples, not product defaults.

It also seeds three workspaces beside `dev`, and stops if it cannot. Sign in to each at
`/t/<name>/login` as `development` / `development-local`:

| Workspace | Plan | Accepted this month |
| --- | --- | --- |
| `free` | None; limited to 5 GiB of ingress | 4.9 GiB |
| `individual` | Individual, 25 GiB included | 30 GiB |
| `team` | Team, 100 GiB included | 112.5 GiB |

Each holds one uploaded File that nothing refers to and one Artifact Card with
a file. To try a purchase, open **Settings → Usage** in `free` or `dev` and
choose a plan. The simulated checkout can confirm, refuse, cancel, notify Wyrd
twice, withhold its notice, or start an outage. Its link works for 30 minutes;
**Continue to payment** opens a new one for the same purchase.

### Pull request review in `dev:full`

`dev:full` also declares the demo app's reusable `code-review` Verifier. Once
the dev tenant's GitHub connection covers `bohmian-ai/wyrd-example-py`, it
registers that repository through the Cards API, bound to the Verifier, so each
non-draft pull request gets a `wyrd/code-review` Check and a `COMMENT` review.
Model answers come from MockServer; everything else is the real integration.

By default, `dev:full` starts a local GitHub App
(`target/debug/dev-github`, from `wyrd-testing`) on `127.0.0.1:8090`. It
serves the local example's `HEAD` as pull request #1 against its first parent.
The review uses committed files only and needs both commits in the checkout.
The mock connects tenant `dev` through the App's install page.
The harness then registers the repository, requests a review of #1 through the
SDK and prints its pull request and report links:

```console
review       pull request #1 admitted: http://localhost:8080/t/dev/repositories/wyrd-example-py/pulls/1?set=<generation>
review       #1 failed; report http://localhost:8080/t/dev/verify/executions/<id>?node=report
```

The pull request's `[wyrd-demo-fail]` title makes MockServer's scripted
reviewer report one high finding, so the review fails and has a finding to
inspect and give feedback on. No model and no github.com reads anything.

To review real pull requests instead, connect your own App:

1. Create your own GitHub App as in
   [Connect GitHub](docs/src/content/docs/operate/connect-github.mdx), with the
   same permissions (Contents read-only, Pull requests and Checks read and
   write) and events (Pull request, Push), installed on
   `bohmian-ai/wyrd-example-py`. Use the loopback server for the browser
   routes:

   | Field | Value |
   | --- | --- |
   | Callback URL | `http://localhost:8080/v1/integrations/github/callback` (match `WYRD_PUBLIC_URL`; use `127.0.0.1:8080` if overriding to loopback IP) |
   | Setup URL | `http://localhost:8080/v1/integrations/github/setup` (match `WYRD_PUBLIC_URL`) |
   | Webhook URL | your relay channel, such as `https://smee.io/<channel>` |

2. Forward the App's webhooks to the server with a relay, as
   [GitHub's webhook testing guide](https://docs.github.com/en/webhooks/testing-and-troubleshooting-webhooks/testing-webhooks)
   describes. Keep it running beside `dev:full`:

   ```console
   pnpm dlx smee-client --url https://smee.io/<channel> --target http://localhost:8080/v1/integrations/github/webhook
   ```

3. Export the App's settings in the shell that runs `dev:full`. Keep the three
   secrets in files outside the repository; never commit them:

   ```console
   export WYRD_GITHUB_APP_ID="<App ID>"
   export WYRD_GITHUB_APP_SLUG="<slug>"
   export WYRD_PUBLIC_URL="http://localhost:8080"
   export WYRD_GITHUB_PUBLIC_URL="$WYRD_PUBLIC_URL"
   export WYRD_GITHUB_OAUTH_CLIENT_ID="<Client ID>"
   export WYRD_GITHUB_OAUTH_CLIENT_SECRET_FILE="$HOME/.config/wyrd-dev-github/client-secret"
   export WYRD_GITHUB_WEBHOOK_SECRET_FILE="$HOME/.config/wyrd-dev-github/webhook-secret"
   export WYRD_GITHUB_APP_PRIVATE_KEY_FILE="$HOME/.config/wyrd-dev-github/app.pem"
   mise run dev:full -- --real-github
   ```

4. While it prints `review       waiting: GitHub connection is not_connected`,
   sign in at <http://localhost:8080/t/dev/login> (matching `WYRD_PUBLIC_URL`
   and `WYRD_GITHUB_PUBLIC_URL`; override both to `http://127.0.0.1:8080` if
   developing on loopback IP) as `development` / `development-local`, open
   <http://localhost:8080/t/dev/settings/integrations/github> and select
   **Connect GitHub**. Install
   the App on the demo repository and authorize it. The browser ends on the
   connection's JSON; go back to the UI yourself.

5. Wait for `review       registered bohmian-ai/wyrd-example-py as
   Repository/wyrd-example-py@<version>`. `review       FAILED` names the
   refusal; `does not cover` means the installation lacks the demo repository.

6. Open a non-draft pull request against `bohmian-ai/wyrd-example-py`. Its
   `wyrd/code-review` Check and `COMMENT` review appear on GitHub, and the
   Repository and its execution appear under **Repositories** and **Verify**.
   Admission alone is not success: wait for the Check. A title starting with
   `[wyrd-demo-fail]` gets a scripted high-severity finding and a failed
   Check. Further pull requests run the same way while the stack runs.

Every `dev:full` start uses a fresh database, so connect GitHub again after
each restart; the harness waits and registers the repository again.

## Contributing Changes

1. For planned work, find the [packet](changes/spec-driven-development.md#change-artifact-lifecycle)
   covering the outcome. Keep its design and approved spec across task PRs.
   Start a short-lived branch from current `main` for one independently
   useful slice. Keep the branch focused on that outcome and its required
   callers, tests and documentation.
2. Make sure the result will build and remain safe to deploy on its own.
   Preserve existing behavior until a planned cutover is complete. Explain
   any changes that must land together.
3. Run the [affected checks and mandatory gates](TESTING.md#which-lane-do-i-run)
   from the repository root. Include the results and relevant constraints
   in the existing task evidence or PR description.
4. Follow the [delivery sequence](changes/spec-driven-development.md#delivery-sequence).
   Obtain independent local review and PASS before pushing and opening
   a PR to `main`. Recheck the fix and affected behavior with an independent
   reviewer before updating the PR. Follow the [escalation guidance](changes/spec-driven-development.md#record-the-verdict-before-handoff)
   if a fix stalls. A maintainer can give [human approval](changes/spec-driven-development.md#merge-approval)
   by personally merging the reviewed PR when repository protections allow it.
5. Start dependent work from the merged result. Independent slices can
   proceed in separate branches. A feature may span several PRs before
   [integrated acceptance](changes/spec-driven-development.md#final-change-verification)
   and release.

## Coding Conventions

- Rust edition `2024`. Workspace deps pin exact major.minor minimum; pre-1.0
  deps pin exact `x.y.z`. No wildcards.
- Library errors use `thiserror`. Binary errors use `anyhow`.
- Public Spec enums and structs are `#[non_exhaustive]`.
- Every wire type derives `schemars::JsonSchema`.
- PyO3 lives only in `sdks/wyrd-sdk-python` and an explicit allowlist.
- Client-tier crates may not depend on `sqlx`, `datafusion`, `deltalake`, or
  cloud SDKs.

### Configuration Secrets

Any `Config` type that carries secrets uses `secrecy::SecretString` with a
custom `Debug` impl that redacts the secret. Plain `String` for secrets is
forbidden.

### Error Code Format

All structured errors carry a stable code in the form
`WYRD_<DOMAIN>_<STATUS>_<SLUG>` (for example `WYRD_REGISTRY_404_CARD_NOT_FOUND`).

## Git

- Use the locally configured identity and follow the [repository Git rules](AGENTS.md#git).
- Use a short, descriptive branch name for each slice.
