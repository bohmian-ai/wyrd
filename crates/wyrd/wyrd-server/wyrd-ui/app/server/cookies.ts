import type { CookieJar, CookieOptions } from '$lib/server/http';

function serializeCookie(name: string, value: string, opts: CookieOptions): string {
  const parts = [`${name}=${value}`, `Path=${opts.path || '/'}`];
  if (opts.maxAge !== undefined) parts.push(`Max-Age=${Math.floor(opts.maxAge)}`);
  if (opts.expires) parts.push(`Expires=${opts.expires.toUTCString()}`);
  if (opts.domain) parts.push(`Domain=${opts.domain}`);
  if (opts.httpOnly) parts.push('HttpOnly');
  if (opts.secure) parts.push('Secure');
  if (opts.sameSite) {
    const ss = opts.sameSite === true ? 'Strict' : opts.sameSite[0].toUpperCase() + opts.sameSite.slice(1);
    parts.push(`SameSite=${ss}`);
  }
  return parts.join('; ');
}

/**
 * One request's cookie jar over the Web `Request`: `cookies` reads what the
 * browser presented and records what the server answers, and `applyTo` writes
 * those answers as `Set-Cookie` headers.
 */
export function createCookieJar(request: Request): { cookies: CookieJar; setCookies: string[]; applyTo: (headers: Headers) => void } {
  const jar = new Map<string, string>();
  const raw = request.headers.get('cookie') ?? '';
  for (const part of raw.split(';')) {
    const trimmed = part.trim();
    if (!trimmed) continue;
    const eq = trimmed.indexOf('=');
    if (eq <= 0) continue;
    jar.set(trimmed.slice(0, eq).trim(), trimmed.slice(eq + 1).trim());
  }

  const setCookies: string[] = [];

  const cookies: CookieJar = {
    get(name) {
      return jar.get(name);
    },
    getAll() {
      return Array.from(jar.entries()).map(([name, value]) => ({ name, value }));
    },
    set(name, value, opts) {
      jar.set(name, value);
      setCookies.push(serializeCookie(name, value, opts));
    },
    delete(name, opts) {
      jar.delete(name);
      setCookies.push(serializeCookie(name, '', { ...opts, maxAge: 0 }));
    },
  };

  const applyTo = (headers: Headers) => {
    for (const c of setCookies) headers.append('set-cookie', c);
  };

  return { cookies, setCookies, applyTo };
}
