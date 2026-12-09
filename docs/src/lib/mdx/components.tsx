import defaultMdxComponents from 'fumadocs-ui/mdx';
import type { MDXComponents } from 'mdx/types';
import { Aside, Steps } from '@/lib/components/Aside';
import { CardSummary } from '@/lib/components/CardSummary';
import { DataTable } from '@/lib/components/DataTable';
import { LangTab, LangTabs } from '@/lib/components/LangTabs';
import { Tab, Tabs } from '@/lib/components/Tabs';
import { WyrdDiagram } from '@/lib/components/WyrdDiagram';
import { WyrdSequence } from '@/lib/components/WyrdSequence';
import { WyrdTimeline } from '@/lib/components/WyrdTimeline';

/**
 * The authoring component set: every tag a content page may use without an
 * import, over the Fumadocs defaults for headings, links, tables, and code.
 * `<CodeFromFile>` is absent on purpose: the build replaces it with a code
 * fence before a page renders.
 */
export const mdxComponents: MDXComponents = {
  ...defaultMdxComponents,
  Aside,
  CardSummary,
  DataTable,
  LangTab,
  LangTabs,
  Steps,
  Tab,
  Tabs,
  WyrdDiagram,
  WyrdSequence,
  WyrdTimeline
};
