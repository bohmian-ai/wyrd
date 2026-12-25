/** What each repository readiness means: whether a pull request starts verification, and what is missing. */
import type { RepositoryReadiness } from '@spa/generated/contracts';

export const READINESS: Readonly<Record<RepositoryReadiness, { readonly tone: 'ok' | 'neutral'; readonly label: string; readonly why: string }>> = {
  ready: { tone: 'ok', label: 'Ready', why: 'Pull requests start verification' },
  inactive: { tone: 'neutral', label: 'Inactive', why: 'GitHub access is missing. Bindings are retained' },
  none: { tone: 'neutral', label: 'Not configured', why: 'The selected version binds no Verifiers' },
  unselected: { tone: 'neutral', label: 'Not selected', why: 'No version is selected' },
  undeclared: { tone: 'neutral', label: 'Not declared', why: 'No Repository Card' },
};

/** What the workspace's GitHub installation allows now. */
export const GITHUB_STATES = {
  active: { tone: 'ok', label: 'Connected' },
  suspended: { tone: 'warn', label: 'Suspended on GitHub' },
  not_connected: { tone: 'neutral', label: 'Not connected' },
} as const;
