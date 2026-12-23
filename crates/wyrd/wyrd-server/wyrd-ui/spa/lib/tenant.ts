/**
 * Single browser owner of tenant route-key validation and pasted-workspace URL
 * extraction. Derives its syntax inputs from the generated `wyrd-spec`
 * `TenantSlug` constants. Browser validation is advisory; Rust verifies access.
 * Workspace creation keeps its narrower slug guidance in `@spa/lib/onboarding`.
 */
import {
  TENANT_SLUG_MAX_LEN,
  TENANT_SLUG_MIN_LEN,
  TENANT_SLUG_PATTERN_SOURCE,
} from '@spa/generated/contracts';

/** Canonical tenant route-key regular expression generated from `wyrd_spec::TenantSlug`. */
export const TENANT_KEY_PATTERN = new RegExp(TENANT_SLUG_PATTERN_SOURCE);

/** Return whether `value` matches the canonical `TenantSlug` route-key grammar. */
export function isValidTenantKey(value: string): boolean {
  return (
    value.length >= TENANT_SLUG_MIN_LEN &&
    value.length <= TENANT_SLUG_MAX_LEN &&
    TENANT_KEY_PATTERN.test(value)
  );
}

/**
 * Extract a valid tenant key from a raw slug or a pasted workspace URL
 * containing `/t/{tenantKey}`. Rejects malformed keys and encoded path
 * separators so callers stay on the current origin with a valid tenant key.
 */
export function tenantKeyOf(input: string): string | null {
  const trimmed = input.trim();
  if (!trimmed || /%2f|%5c/i.test(trimmed)) return null;
  const raw = (/\/t\/([^/?#]+)/.exec(trimmed)?.[1] ?? trimmed).trim();
  return isValidTenantKey(raw) ? raw : null;
}
