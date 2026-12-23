# Settings → Integrations → GitHub

[Interactive mock](index.html) · [C](c.png) · [Dark](dark.png) · [Narrow](narrow.png) · [Styles](study.css) · [Interaction](study.js)

**C · Hybrid approved.** From [Review → Repositories](../repository-list/index.html), open GitHub connection. Check the installation, then compare billing-worker, docs-site and support-api. All three have GitHub access. Only support-api has a selected policy with Verifier bindings. The Card version opens the version supplied by the listing. A version can be readable without being selected.

[GitHub](https://docs.github.com/en/apps/using-github-apps/reviewing-and-modifying-installed-github-apps) owns repository grants, suspension and uninstall. [Greptile](https://www.greptile.com/docs/introduction) pairs App installation and repository selection. [CodeRabbit](https://docs.coderabbit.ai/platforms/overview) can start default reviews after connecting. [Linear](https://linear.app/docs/code-and-reviews) distinguishes workspace code access from personal settings. Wyrd keeps one workspace connection and requires explicit bindings for automated review.

## States and boundaries

- Connect continues on GitHub in the same tab. Show connected only after the server confirms association. App secrets and personal credentials stay outside this page.
- [Lost access](lost.png) explains suspension or removal. Empty selection is a separate connected state. GitHub manages repository scope. Removing access stops new verification and cancels unfinished executions for that repository.
- Unavailable Cards preserves GitHub inventory. A partial listing leaves unmatched registrations unknown. Offer declaration only when absence is established. A denied connection exposes no inventory. Keep existing request-access behavior where authorized.
- [Confirmation](confirm.png) uses loaded data. Never describe a partial count as exhaustive. Disconnect releases the workspace connection, stops new verification, cancels unfinished executions and preserves Cards, versions, verdicts and evidence. GitHub uninstall is independent.
- Preserve the [existing connection then bounded listing](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/repositories.ts) with at most 200 joined rows, no per-row requests, and no second read to open confirmation. Follow the [integration route](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-settings-integrations-github.tsx), [association contract](../../../../../../architecture/wyrd-design.md#github-app-association) and [permissions](../../../../../../architecture/wyrd-security-posture.md#github-app-association).

The study selector simulates seven states. Only support-api and billing-worker have linked detail examples. Provider actions are previews and disconnect changes local sample state only. The Settings sidebar is illustrative pending its own review.
