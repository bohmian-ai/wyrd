/**
 * Browser-safe tenant route-key grammar and extraction helpers.
 * Mirrors `wyrd_spec::TenantSlug` (`validate_tenant_slug`).
 * Workspace creation deliberately enforces a narrower slug policy in `app/lib/onboarding.ts`.
 */

/** Canonical tenant route-key pattern, as minted and validated by Rust. */
export const TENANT_KEY_PATTERN = /^[a-z0-9][a-z0-9_-]{0,62}$/;

/** Return whether `value` matches the tenant route-key grammar. */
export function isValidTenantKey(value: string): boolean {
  return TENANT_KEY_PATTERN.test(value);
}

/**
 * Extract a valid tenant key from a raw slug or a pasted workspace URL
 * containing `/t/{tenantKey}`. Returns `null` when neither yields a valid key.
 */
export function tenantKeyOf(input: string): string | null {
  const raw = (/\/t\/([^/?#]+)/.exec(input)?.[1] ?? input).trim();
  return isValidTenantKey(raw) ? raw : null;
}
