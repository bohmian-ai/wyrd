// Serve docs/build under the deploy base, as the static host does, including
// its 404.html for an unknown URL. Usage: node scripts/preview.mjs [--host H] [--port P]
import { createReadStream, existsSync, statSync } from 'node:fs';
import { createServer } from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import { BASE } from '../site.js';

const BUILD = fileURLToPath(new URL('../build/', import.meta.url));
/** @type {Record<string, string>} */
const TYPES = {
  '.css': 'text/css',
  '.html': 'text/html',
  '.js': 'text/javascript',
  '.json': 'application/json',
  '.md': 'text/markdown',
  '.svg': 'image/svg+xml',
  '.txt': 'text/plain',
  '.woff2': 'font/woff2',
  '.xml': 'application/xml'
};

const { values } = parseArgs({ options: { host: { type: 'string', default: '127.0.0.1' }, port: { type: 'string', default: '4173' } } });

createServer((request, response) => {
  const { pathname } = new URL(request.url ?? '/', 'http://localhost');
  // `normalize` collapses `..`, so a request cannot leave the build directory.
  let file = path.join(BUILD, path.normalize(decodeURIComponent(pathname.slice(BASE.length))));
  if (existsSync(file) && statSync(file).isDirectory()) file = path.join(file, 'index.html');
  const found = pathname.startsWith(`${BASE}/`) && existsSync(file);
  if (!found) file = path.join(BUILD, '404.html');
  response.writeHead(found ? 200 : 404, { 'content-type': TYPES[path.extname(file)] ?? 'application/octet-stream' });
  createReadStream(file).pipe(response);
}).listen(Number(values.port), values.host, () => console.log(`http://${values.host}:${values.port}${BASE}/`));
