/**
 * Shared post-login return-target validator for both SSR and SPA hosts.
 * Accepts exact `/t/{tenantKey}` root and nested `/t/{tenantKey}/...` paths on
 * the same origin only; rejects off-site URLs, protocol-relative URLs, and
 * other tenants.
 */
export function safeNextPath(raw: string | null | undefined, tenantKey: string, requestUrl: string | URL): string | null {
  if (!raw) return null;
  try {
    const base = requestUrl instanceof URL ? requestUrl : new URL(requestUrl);
    if (!URL.canParse(raw, base)) return null;
    const target = new URL(raw, base);
    const prefix = `/t/${encodeURIComponent(tenantKey)}`;
    if (target.origin !== base.origin) return null;
    if (target.pathname !== prefix && !target.pathname.startsWith(`${prefix}/`)) return null;
    return target.pathname + target.search + target.hash;
  } catch {
    return null;
  }
}
