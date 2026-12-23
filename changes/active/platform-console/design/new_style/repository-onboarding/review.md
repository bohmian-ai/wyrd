# Repository onboarding

[Interactive mock](index.html) · [C](c.png) · [Dark](dark.png) · [Narrow](narrow.png)

**C · Contextual setup approved.** In the [directory](../repository-list/index.html), choose No Card and open northstar/billing-worker. The example workspace grants GitHub access. Its Repository Card has yet to be declared.

[GitHub advanced setup](https://docs.github.com/en/code-security/how-tos/find-and-fix-code-vulnerabilities/configure-code-scanning/configuring-advanced-setup-for-code-scanning) starts from a generated workflow developers customize. [Greptile](https://www.greptile.com/changelog) offers terminal onboarding alongside the dashboard. [CodeRabbit](https://docs.coderabbit.ai/platforms/overview) walks through connecting the provider and granting access. [Linear](https://linear.app/docs/review-agent) separates GitHub access from automatic review scope and supports in-repository guidance. These are precedents for individual steps.

The [loader](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/repositories.ts) reads the connection, then one reachable undeclared repository by ID. Preserve the permission and missing-repository behavior. The [existing page](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/repositories/RepositoryDeclare.tsx) supplies the template and command. The example checkout is static instructional content. It requires no repository file reads, local filesystem access, polling or writes.

Copy the TOML into the checkout root, adapt the example path to a real Verifier definition, then run the CLI in that directory. Preserve unrelated configuration if the file exists. The [declaration contract](../../../../../../architecture/wyrd-design.md#repository-selection) selects an exact version on success. Copying either snippet leaves the repository unchanged. The UI cannot infer command completion.

[Markup](index.html) · [Styles](study.css) · [Interactions](study.js) · [Offline TOML highlighting](highlight.mjs) · [Token fixture](tokens.js). The study uses the shared Wyrd tokenizer. The fictional GitHub destination is disabled.
