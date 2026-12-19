# Console design cleanup

The [gallery](index.html) contains the selected layouts and their scenario views.
Use the [reference index](references.md) for the decisions and source files.
The shared Card frame is illustrated through approved kind-specific content.

## What changed

| Area | Approved reference | Cleanup |
| --- | --- | --- |
| Workspace | [Shell](shells/index.html) and [type and color](review.md) | Kept the 56px product rail, 208px initial sidebar, 48px header target and 24px status line. Removed the Govern entry, layout buttons and numbered layout shortcuts. |
| Verify | [Results](tables/index.html) and [Execution](executions/index.html) | Kept verdict-first rows and judgment-first detail. The [multi-step workflow](review-workflow/index.html#sweeps) owns graph-first execution. |
| Observe | [Waterfall](traces/a-mixed.png), [Tree](traces/tree.png), [Graph](traces/graph.png) | Kept the compact 26px waterfall, standard OTel and mixed GenAI examples, and right and bottom inspector positions. Docking is a user action. |
| Registry | [Registry](registry/index.html), [Card frame](card-detail/review.md), [bindings](binding-detail/index.html) | Removed retired Card kinds, corresponding rows and versioned activation and destination references. The shared frame governs chrome. Each Card study governs its body. |
| Review | [Verifier navigation](review-navigation/index.html) and [findings](findings/index.html) | Kept sidebar selection and its narrow tab fallback. Removed the earlier standalone PR treatment. |
| Settings | [Roles](roles/index.html), [Secrets](secrets/index.html) and [lifecycle](lifecycle/index.html) | Removed the competing permission editor and old subscription simulation. The lifecycle retains the approved plan comparison and current anniversary pricing examples. |
| Platform | [Overview](platform-overview/index.html), [quotas](quota/index.html) and [configuration](platform-config/index.html) | Reused the grouped platform sidebar for quotas and the bundled Inter weights. Removed stored-secret maintenance examples and the unapproved Performance study. |
| Entry | [Workspace](workspace-login/index.html) and [Platform](platform-auth/index.html) | Keep separate human sign-in flows and contextual platform confirmation. Recovery email belongs in Account. |

Gateway capture is a [workspace control](gateway-capture/index.html). Platform
administration does not grant access to workspace traces, prompts, captured
requests, responses or credential values. The [approved operational trace study](platform-performance/review.md#operational-traces--a-approved) covers server diagnostics only.

## Final reconciliation

The final offline check opened all 78 gallery entries in Chrome and checked
local Markdown and HTML targets. The gallery links 429 console screenshots.
The five brand images and 36 plot fixtures are supporting assets. The approved
Prompt and Agent studies exercise the shared Card frame. The provisional
standalone Card bodies, legacy sign-in mock and superseded runtime and pricing
proposals have been removed. The [Usage examples](usage/review.md) distinguish
calendar quantities from subscription terms. The [authentication studies](references.md)
reflect human-only sign-in. This pass establishes reference coverage only.
