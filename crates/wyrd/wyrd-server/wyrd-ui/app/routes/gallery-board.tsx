/**
 * One approved canvas board PNG for the gallery's checkpoint links, read from
 * the change packet in this checkout. Development only.
 */
import { readFile } from 'node:fs/promises';
import type { LoaderFunctionArgs } from 'react-router';

/** The approved canvas boards in this checkout. */
const BOARDS = new URL('../../../../../../changes/active/wyrd-ui-main-integration/references/canvas/png/', import.meta.url);

/**
 * Answers the named board's PNG.
 *
 * # Errors
 *
 * Throws a 404 `Response` outside development, for a name that is not a plain
 * word, or when the board does not exist.
 */
export async function loader({ params }: LoaderFunctionArgs) {
  const name = params.name ?? '';
  if (!import.meta.env.DEV || !/^[A-Za-z]+$/.test(name)) throw new Response(null, { status: 404 });
  const image = await readFile(new URL(`${name}.png`, BOARDS)).catch(() => {
    throw new Response(null, { status: 404 });
  });
  return new Response(new Uint8Array(image), { headers: { 'content-type': 'image/png' } });
}
