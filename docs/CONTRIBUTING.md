# Docs contributing

The docs site is a static React Router and Fumadocs app under `docs/`, prerendered to `docs/build`. Pages live in `src/content/docs/`. A page that uses a component (`<LangTabs>`, `<CodeFromFile>`, `<Aside>`, a diagram) is an `.mdx` file and compiles as MDX: a `{` or `<` outside a code span or fence opens an expression or a tag, so put such text in backticks. A page without components may be plain `.md`; it compiles as Markdown, so a component tag in it renders as literal text. The extension never changes the page's address. Publish a page only when its procedure or reference matches current Wyrd behavior; the site stays coherent with any subset of pages, including none.

Use repository tasks for normal work:

```sh
mise run docs:dev
mise run docs:generate
mise run docs:check
```

Contributor-only commands are acceptable when they are labelled for maintainers and are not presented as the public path.

```sh contributor
pnpm test
pnpm check
```

`pnpm check` is `mise run docs:typecheck`. Each built page also has a plain-Markdown twin at `<slug>.md`, with embedded sources expanded; the dev server does not serve it.

## Publishing a page

- One guide covers one outcome. Publish guides one at a time; finish and prove one before starting the next.
- A guide's code comes from a local example under `examples/` that a journey test runs on a real server. Changing that example selects the docs check and its journeys in CI and republishes the site.
- Prove the page before publishing it: a guide by running its steps at the documented release, a concept against its owning section in `architecture/`, a reference against its schema, API, configuration, or runtime catalog.
- A page whose accuracy is unproven is set to `draft: true`, not published with a warning. Drafts are absent from production routes, navigation, search, and `llms.txt`.

## Page frontmatter

Navigation, search, the landing page's section links, and `llms.txt` are all derived from frontmatter. A page appears in them once its file exists.

| Field | Required | Values |
| --- | --- | --- |
| `title` | yes | Page heading and sidebar label, and, followed by the site name, the browser title. Name the reader's goal or the contract. Start the body at `##`; a `#` heading fails the build. |
| `browserTitle` | no | Full browser and social title when the search title must differ from the heading |
| `pillar` | yes | `wyrd`, `fathom`, or `shared` |
| `section` | yes | `Get started`, `Build and verify`, `Connect`, `Operate`, `Understand`, or `Reference` |
| `topic` | under `Build and verify` only | `Declare`, `Observe`, or `Verify` |
| `order` | no | Number; lower sorts first within its section or topic |
| `description` | no | One sentence, used in search, metadata, and `llms.txt` |
| `draft` | no | `true` keeps the page out of production builds |

An unknown `section` or `topic` fails the build. The "Last updated" date comes from the last commit that changed the page file, so an uncommitted page shows none; do not set it by hand.

## Generated pages

`mise run docs:generate` rewrites `public/llms.txt` and `public/llms-full.txt` from the content tree, and refreshes generated reference pages in `src/content/docs/api/`. A generated page is never created by the generator; to publish one, add its file (for example `src/content/docs/api/errors.md`) and run the task. `mise run docs:check` fails when generated output is stale or uncommitted.
