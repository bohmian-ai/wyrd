import type { Cookies, CookieSerializeOptions } from './shims/sveltekit';

function serializeCookie(name: string, value: string, opts: CookieSerializeOptions & { path: string }): string {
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
 * Standard Web Request/Response cookie jar compatible with SvelteKit's `Cookies` interface
 * so `browserSessions` and `relayCookies` work unchanged in React Router v7 loaders/actions.
 */
export function createCookieJar(request: Request): { cookies: Cookies; setCookies: string[]; applyTo: (headers: Headers) => void } {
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

  const cookies: Cookies = {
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
    serialize(name, value, opts) {
      return serializeCookie(name, value, opts);
    },
  };

  const applyTo = (headers: Headers) => {
    for (const c of setCookies) headers.append('set-cookie', c);
  };

  return { cookies, setCookies, applyTo };
}
