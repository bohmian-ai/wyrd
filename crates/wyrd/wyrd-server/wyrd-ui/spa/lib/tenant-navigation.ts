/**
 * Single owner of post-login same-origin return-target validation.
 * Accepts exact `/t/{tenantKey}` root and nested `/t/{tenantKey}/...` paths on
 * the current origin only; rejects foreign origins, protocol-relative targets,
 * backslashes, encoded path separators, and cross-tenant paths.
 */
import { isValidTenantKey } from './tenant';

export function safeNextPath(
  raw: string | null | undefined,
  tenantKey: string,
  requestUrl: string | URL,
): string | null {
  if (!raw || !isValidTenantKey(tenantKey)) return null;
  if (raw.startsWith('//') || raw.includes('\\') || /%2f|%5c/i.test(raw)) return null;
  try {
    const base = requestUrl instanceof URL ? requestUrl : new URL(requestUrl);
    if (!URL.canParse(raw, base)) return null;
    const target = new URL(raw, base);
    const prefix = `/t/${encodeURIComponent(tenantKey)}`;
    if (target.origin !== base.origin) return null;
    if (/%2f|%5c/i.test(target.pathname)) return null;
    if (target.pathname !== prefix && !target.pathname.startsWith(`${prefix}/`)) return null;
    return target.pathname + target.search + target.hash;
  } catch {
    return null;
  }
}
