/**
 * Pure, browser-safe Account key lifecycle, pagination, timestamp formatting,
 * and identity-provider presentation helpers shared by SSR and SPA hosts.
 * The server remains authoritative for all limits and permissions.
 */
import type { AccountAuthentication } from './browser-contracts';

/** Longest personal API key lifetime the server accepts, in days. */
export const MAX_KEY_LIFETIME_DAYS = 365;

/** Default personal API key lifetime suggested when creating a key, in days. */
export const DEFAULT_KEY_LIFETIME_DAYS = 30;

/** Validate a requested personal key lifetime in whole days (1..=365). */
export function isValidKeyLifetimeDays(days: number): boolean {
  return Number.isSafeInteger(days) && days >= 1 && days <= MAX_KEY_LIFETIME_DAYS;
}

/** Convert a key lifetime in whole days to seconds for the wire request. */
export function keyLifetimeSeconds(days: number): number {
  return days * 86_400;
}

/** Build the principal-relative credentials list path with optional cursor pagination. */
export function credentialsPath(principalId: string, after: string | null, limit = 50): string {
  const cursor = after ? `&cursor=${encodeURIComponent(after)}` : '';
  return `/principals/${encodeURIComponent(principalId)}/credentials?limit=${limit}${cursor}`;
}

/** Whether an API key is active, expired, or revoked at `now`. */
export function keyState(
  key: { readonly revoked_at: string | null; readonly expires_at: string | null },
  now = Date.now(),
): 'active' | 'expired' | 'revoked' {
  if (key.revoked_at) return 'revoked';
  if (key.expires_at && Date.parse(key.expires_at) <= now) return 'expired';
  return 'active';
}

/** Presentation pill props for each API key lifecycle state. */
export const KEY_PILL = {
  active: { tone: 'ok', label: 'Active' },
  expired: { tone: 'off', label: 'Expired' },
  revoked: { tone: 'off', label: 'Revoked' },
} as const;

/** Human label for how an account authenticates. */
export const PROVIDER_LABEL: Record<AccountAuthentication, string> = {
  google: 'Google',
  github: 'GitHub',
  sso: 'Single sign-on',
  password: 'Password',
};

/** External identity source phrase for non-password accounts. */
export const IDENTITY_SOURCE_LABEL: Record<Exclude<AccountAuthentication, 'password'>, string> = {
  google: 'Google',
  github: 'GitHub',
  sso: 'your company',
};

/** Format an ISO instant as `YYYY-MM-DD HH:MM`, or `—` when absent. */
export function formatAccountTimestamp(value: string | null | undefined): string {
  return value ? new Date(value).toISOString().slice(0, 16).replace('T', ' ') : '—';
}
