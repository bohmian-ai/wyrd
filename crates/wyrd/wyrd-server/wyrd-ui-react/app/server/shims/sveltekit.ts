export interface CookieSerializeOptions {
  path?: string;
  httpOnly?: boolean;
  secure?: boolean;
  sameSite?: 'lax' | 'strict' | 'none' | boolean;
  maxAge?: number;
  domain?: string;
  expires?: Date;
  encode?: (value: string) => string;
}

export interface Cookies {
  get(name: string): string | undefined;
  getAll(): Array<{ name: string; value: string }>;
  set(name: string, value: string, opts: CookieSerializeOptions & { path: string }): void;
  delete(name: string, opts: CookieSerializeOptions & { path: string }): void;
  serialize(name: string, value: string, opts: CookieSerializeOptions & { path: string }): string;
}

export class HttpError extends Error {
  status: number;
  body: Record<string, unknown>;
  constructor(status: number, body: Record<string, unknown>) {
    super(String(body.message ?? body.title ?? `HTTP ${status}`));
    this.status = status;
    this.body = body;
  }
}

export function error(status: number, body: string | Record<string, unknown>): never {
  throw new HttpError(status, typeof body === 'string' ? { message: body } : body);
}

export function isHttpError(e: unknown, status?: number): e is HttpError {
  return e instanceof HttpError && (status === undefined || e.status === status);
}

export function json(data: unknown, init?: ResponseInit): Response {
  const headers = new Headers(init?.headers);
  if (!headers.has('content-type')) headers.set('content-type', 'application/json');
  return new Response(JSON.stringify(data), { ...init, headers });
}

export function fail<T>(status: number, data: T): { status: number; data: T } {
  return { status, data };
}

export function redirect(status: number, location: string): never {
  throw new Response(null, { status, headers: { location } });
}

export type RequestEvent = {
  request: Request;
  url: URL;
  params: Record<string, string>;
  cookies: Cookies;
  locals: App.Locals;
  platform?: Record<string, unknown>;
  setHeaders: (headers: Record<string, string>) => void;
};
