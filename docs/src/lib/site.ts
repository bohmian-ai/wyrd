// Where the site lives, for application code. docs/site.js is the one owner of
// BASE and ORIGIN; this adds what is derived from them.
import { BASE, ORIGIN } from '../../site.js';

export { BASE, ORIGIN };

/** The published site URL, origin plus base, without a trailing slash. */
export const SITE = `${ORIGIN}${BASE}`;

export const GITHUB_URL = 'https://github.com/bohmian-ai/wyrd';

/** A base-free site path (`/` or `/section/page/`) as a served href. */
export function withBase(path: string): string {
  return `${BASE}${path}`;
}

/** A base-free site path as its absolute production URL. */
export function canonical(path: string): string {
  return `${SITE}${path}`;
}
