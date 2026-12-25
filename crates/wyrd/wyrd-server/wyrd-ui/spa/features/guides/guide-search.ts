/** What a Getting started URL selects: the guide, its language, and how the Verifier is written. */
export const GUIDES = { verification: 'Verification', bifrost: 'Bifrost', opentelemetry: 'OpenTelemetry' } as const;
export const GUIDE_LANGUAGES = { python: 'Python', typescript: 'TypeScript', rust: 'Rust' } as const;

export type Guide = keyof typeof GUIDES;
export type GuideLanguage = keyof typeof GUIDE_LANGUAGES;

export interface GuideSearch {
  readonly guide: Guide;
  readonly lang: GuideLanguage;
  /** Present when the verification guide shows Card files instead of the SDK. */
  readonly authoring?: 'yaml';
}

const named = <T extends string>(names: Record<T, string>, value: unknown, fallback: T): T =>
  typeof value === 'string' && Object.hasOwn(names, value) ? (value as T) : fallback;

/** Read a guide selection; anything unknown falls back to the first guide in Python. */
export function parseGuideSearch(search: Record<string, unknown>): GuideSearch {
  return {
    guide: named(GUIDES, search.guide, 'verification'),
    lang: named(GUIDE_LANGUAGES, search.lang, 'python'),
    ...(search.authoring === 'yaml' && { authoring: 'yaml' }),
  };
}
