import { AsyncLocalStorage } from 'node:async_hooks';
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

/** One request's cookie jar: what the browser presented, and the `Set-Cookie` answers queued for its response. */
export type RequestCookies = { cookies: CookieJar; setCookies: string[] };

/**
 * What one request shares among its middleware, loaders and actions: one
 * cookie jar, so every cookie Rust sets or clears reaches the response, and
 * the reads made once per request, keyed by what they read.
 */
type Scope = { jar: RequestCookies; once: Map<string, Promise<unknown>> };

const scope = new AsyncLocalStorage<Scope>();

function newJar(request: Request): RequestCookies {
  const entries: Array<{ name: string; value: string }> = [];
  const raw = request.headers.get('cookie') ?? '';
  for (const part of raw.split(';')) {
    const trimmed = part.trim();
    if (!trimmed) continue;
    const eq = trimmed.indexOf('=');
    if (eq <= 0) continue;
    entries.push({ name: trimmed.slice(0, eq).trim(), value: trimmed.slice(eq + 1).trim() });
  }

  const setCookies: string[] = [];

  const replace = (name: string, next?: string) => {
    for (let index = entries.length - 1; index >= 0; index -= 1) {
      if (entries[index].name === name) entries.splice(index, 1);
    }
    if (next !== undefined) entries.push({ name, value: next });
  };

  const cookies: CookieJar = {
    get(name) {
      return entries.find((entry) => entry.name === name)?.value;
    },
    getAll() {
      return entries.map((entry) => ({ ...entry }));
    },
    set(name, value, opts) {
      replace(name, value);
      setCookies.push(serializeCookie(name, value, opts));
    },
    delete(name, opts) {
      replace(name);
      setCookies.push(serializeCookie(name, '', { ...opts, maxAge: 0 }));
    },
  };

  return { cookies, setCookies };
}

/**
 * This request's cookie jar. Inside `withRequestScope` every caller shares
 * one jar, whose answers the root middleware writes to the response, redirects
 * and refusals included; outside one (a unit test) it is a fresh jar.
 */
export function createCookieJar(request: Request): RequestCookies {
  return scope.getStore()?.jar ?? newJar(request);
}

/**
 * The value `read` resolves, read at most once per request under `key`;
 * concurrent loaders join the first read. Outside a request scope it reads
 * every time. A later request reads again, so authority is always current.
 */
export function oncePerRequest<T>(key: string, read: () => Promise<T>): Promise<T> {
  const once = scope.getStore()?.once;
  if (!once) return read();
  let pending = once.get(key) as Promise<T> | undefined;
  if (!pending) once.set(key, (pending = read()));
  return pending;
}

/**
 * Forget every read made once so far in this request, so the loaders that
 * revalidate after an action read the authority that action left.
 */
export function forgetRequestReads(): void {
  scope.getStore()?.once.clear();
}

/**
 * Run `next` with one shared jar and once-per-request reads, then answer its
 * response with every cookie Rust set or cleared during the request.
 */
export async function withRequestScope(request: Request, next: () => Promise<Response>): Promise<Response> {
  const jar = newJar(request);
  const response = await scope.run({ jar, once: new Map() }, next);
  if (!jar.setCookies.length) return response;
  // A redirect or relayed upstream answer has immutable headers, so the response is rebuilt rather than edited.
  const headers = new Headers(response.headers);
  for (const cookie of jar.setCookies) headers.append('set-cookie', cookie);
  return new Response(response.body, { status: response.status, statusText: response.statusText, headers });
}
