// Fumadocs MDX configuration: where pages live and how each one compiles.
// vite.config.ts hands this module to the `fumadocs-mdx/vite` plugin.
import { rehypeCodeDefaultOptions } from 'fumadocs-core/mdx-plugins';
import { defineConfig, defineDocs, frontmatterSchema } from 'fumadocs-mdx/config';
import { metaHighlight, rehypeLeadIns, remarkBodyHeadings, remarkCodeFromFile, remarkDrafts } from './src/lib/mdx/plugins.js';
import { lastCommitDate } from './src/lib/updated.js';
import { wyrdCode } from './src/lib/shiki-theme.js';

// The content collection. Wyrd's own frontmatter fields (pillar, section,
// topic, order, draft, browserTitle) pass through untouched: `lib/content.ts`
// is their one validator and fails the build naming the file. `updated` is
// always the page's last commit date, replacing anything authored by hand; it
// lives in the frontmatter so metadata loads without compiling the page body.
export const docs = defineDocs({
  dir: 'src/content/docs',
  docs: {
    schema: ({ path }) => frontmatterSchema.passthrough().transform((data) => ({ ...data, updated: lastCommitDate(path) }))
  }
});

export default defineConfig({
  mdxOptions: {
    // Pages are `.md` files that use components, so every page compiles as MDX.
    format: 'mdx',
    remarkPlugins: [remarkDrafts, remarkBodyHeadings, remarkCodeFromFile],
    rehypePlugins: [rehypeLeadIns],
    rehypeCodeOptions: {
      themes: { light: wyrdCode, dark: wyrdCode },
      transformers: [...(rehypeCodeDefaultOptions.transformers ?? []), metaHighlight]
    }
  }
});
