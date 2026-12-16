/**
 * The BFF's two native Web primitives: the refusal every server module throws
 * and the cookie jar the auth modules read and relay through.
 */

/** The attributes of one cookie the jar sets or clears. */
export interface CookieOptions {
  path: string;
  httpOnly?: boolean;
  secure?: boolean;
  sameSite?: 'lax' | 'strict' | 'none' | boolean;
  maxAge?: number;
  domain?: string;
  expires?: Date;
  /** Named by `relayCookies` to say the value is written as the server sent it. */
  encode?: (value: string) => string;
}

/** One request's cookies: those the browser presented, and those to answer it with. */
export interface CookieJar {
  get(name: string): string | undefined;
  getAll(): Array<{ name: string; value: string }>;
  set(name: string, value: string, options: CookieOptions): void;
  delete(name: string, options: CookieOptions): void;
}

/** A refusal carrying its HTTP status and its problem body. */
export class HttpError extends Error {
  readonly status: number;
  readonly body: Record<string, unknown>;

  constructor(status: number, body: Record<string, unknown>) {
    super(String(body.message ?? body.title ?? `HTTP ${status}`));
    this.status = status;
    this.body = body;
  }
}

/** Throw `body` as the refusal of this request under `status`. */
export function httpError(status: number, body: Record<string, unknown>): never {
  throw new HttpError(status, body);
}

/** Whether `cause` is a refusal thrown by {@link httpError}. */
export function isHttpError(cause: unknown): cause is HttpError {
  return cause instanceof HttpError;
}
