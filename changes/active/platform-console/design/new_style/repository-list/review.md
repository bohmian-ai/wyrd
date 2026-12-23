# Review · Repositories

[Interactive mock](index.html) · [C](c.png) · [Dark](dark.png) · [Narrow](narrow.png) · [Styles](study.css) · [Interaction](study.js)

**C · Hybrid approved.** Find checkout-web and docs-site. Both stop short of automatic review. The first retains two bindings after GitHub access was removed. The second still has access but its selected version declares no Verifiers. Filter by No Card to find accessible repositories awaiting declaration.

| Precedent | Application |
| --- | --- |
| [GitHub Apps](https://docs.github.com/en/apps/using-github-apps/reviewing-and-modifying-installed-github-apps) scope installation access to repositories. | Keep access visible separately from verification readiness. |
| [Greptile](https://www.greptile.com/changelog) distinguishes connecting the provider from enabling repositories for review. | Show whether automation is ready. Wyrd derives this from policy and access. |
| [CodeRabbit](https://docs.coderabbit.ai/knowledge-base) offers organization and repository configuration. | Link to connection settings separately from the versioned Repository Card. |
| [Linear Reviews](https://linear.app/docs/reviews) supports focused review tabs and optional repository context. | Reuse the four existing Wyrd filters. PR activity stays in Pull requests and repository detail. |

C leads with identity and readiness, reserves explanations for exceptions and keeps configuration aligned. At narrow widths C stacks the same facts.

[Repository listing](../../../../../../architecture/wyrd-design.md#repository-listing) owns ordering, visibility, search and 50-row default pagination. Preserve the [existing index](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/repositories.ts) pairing of connection and listing reads in parallel. No activity reads per repository. Preserve the server's selected version and row destination separately. Missing connection permission must never imply zero accessible repositories. Keep registered Cards visible when the connection read fails and respect the server's inclusion of undeclared rows.

This offline study filters 12 fictional rows locally. Destination previews indicate navigation only. The support-api preview links to the saved Card study. Production retains URL filters, cursor navigation and existing authorization. Ready describes configuration and conveys no review outcome.
