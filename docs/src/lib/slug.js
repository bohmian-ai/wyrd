// Deterministic content-path → slug map: the single slug authority for
// routes, navigation, and the build scripts; scripts/generate_llms_txt.py
// mirrors it. index → directory root; the extension and any trailing slash
// are removed. Pure, so both the browser bundle and Node scripts import it.

/**
 * @param {string} path a content path, absolute from the docs root
 *   (`/src/content/docs/a/b.md`) or relative to the content tree (`a/b.md`)
 * @returns {string}
 */
export function toSlug(path) {
  return path
    .replace(/^\/?(src\/content\/docs|mocks\/pages)\//, '')
    .replace(/\.(mdx|md)$/, '')
    .replace(/(^|\/)index$/, '$1')
    .replace(/\/$/, '');
}
