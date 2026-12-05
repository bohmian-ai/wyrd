/**
 * The inline preview policy for retained execution files, shared by the
 * browser previewers and the resource route that serves them, so the two can
 * never disagree about what may be read or rendered inline.
 */

/** The largest text file read for an inline preview. */
export const TEXT_MAX = 256 * 1024;
/** The largest image or PDF rendered inline. */
export const MEDIA_MAX = 10 * 1024 * 1024;

/** Types the browser may render inline, by extension. SVG is absent on purpose: it can carry script, so it previews as text. */
const INLINE: Record<string, string> = {
  png: 'image/png',
  jpg: 'image/jpeg',
  jpeg: 'image/jpeg',
  gif: 'image/gif',
  webp: 'image/webp',
  avif: 'image/avif',
  pdf: 'application/pdf',
};

/** Types named for the reader only; none is rendered inline. */
const NAMED: Record<string, string> = {
  json: 'application/json',
  jsonl: 'application/jsonl',
  yaml: 'application/yaml',
  yml: 'application/yaml',
  md: 'text/markdown',
  txt: 'text/plain',
  log: 'text/plain',
  csv: 'text/csv',
  svg: 'image/svg+xml',
  html: 'text/html',
  docx: 'application/vnd.openxmlformats-officedocument.wordprocessingml.document',
  pptx: 'application/vnd.openxmlformats-officedocument.presentationml.presentation',
  xlsx: 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet',
  doc: 'application/msword',
  ppt: 'application/vnd.ms-powerpoint',
  xls: 'application/vnd.ms-excel',
  zip: 'application/zip',
  gz: 'application/gzip',
  tar: 'application/x-tar',
  parquet: 'application/vnd.apache.parquet',
};

/** Extensions never read as text: office documents, archives and other binaries. */
const BINARY = new Set(['docx', 'pptx', 'xlsx', 'doc', 'ppt', 'xls', 'zip', 'gz', 'tgz', 'tar', 'bz2', 'xz', '7z', 'parquet', 'arrow', 'bin', 'exe', 'so', 'dylib', 'wasm', 'pkl', 'pt', 'onnx', 'npy', 'npz', 'mp3', 'mp4', 'mov', 'wav', 'bmp', 'tiff', 'ico', 'heic']);

const extension = (path: string) => (/\.([a-z0-9]+)$/i.exec(path)?.[1] ?? '').toLowerCase();

/** The content type a file's extension names; `application/octet-stream` when it names none. */
export const contentTypeOf = (path: string) => INLINE[extension(path)] ?? NAMED[extension(path)] ?? 'application/octet-stream';

/** The content type the download route may serve inline for `path`, else undefined: images and PDFs only. */
export const inlineTypeOf = (path: string): string | undefined => INLINE[extension(path)];

/** Whether a content type the server names is one the download route may serve inline. */
export const isInlineType = (type: string) => Object.values(INLINE).includes(type);

/** Declared input formats whose canonical name is not their file extension. */
const FORMAT_EXTENSIONS: Record<string, string> = { text: 'txt', markdown: 'md', tar_gz: 'gz' };

/** The path the preview policy reads for an input file: its declared format is its type, whatever its display filename says. */
export const formatPath = (name: string, format: string) => `${name}.${FORMAT_EXTENSIONS[format] ?? format}`;

/** How one retained file may be previewed inline, or why it may not. */
export type PreviewKind = { readonly kind: 'text' | 'image' | 'pdf' } | { readonly kind: 'blocked'; readonly why: string };

/** The one size and type guard every inline preview passes: the route enforces it before reading, the browser before asking. */
export function previewOf(path: string, bytes: number): PreviewKind {
  const type = inlineTypeOf(path);
  if (type) return bytes <= MEDIA_MAX ? { kind: type === 'application/pdf' ? 'pdf' : 'image' } : { kind: 'blocked', why: 'Larger than the 10 MiB inline preview bound.' };
  if (BINARY.has(extension(path))) return { kind: 'blocked', why: 'This file type has no inline preview.' };
  return bytes <= TEXT_MAX ? { kind: 'text' } : { kind: 'blocked', why: 'Larger than the 256 KiB text preview bound.' };
}

/** One publication of one producer attempt, and optionally one file of a directory publication. */
export interface PublicationRef {
  readonly step: string;
  readonly name: string;
  readonly producer: { readonly attempt: number; readonly item_index?: number | null; readonly iteration_index?: number | null };
  readonly path?: string;
}

/** The query that names `ref` on the execution resource routes; also its cache identity. */
export function publicationQuery(ref: PublicationRef): URLSearchParams {
  const query = new URLSearchParams({ step: ref.step, name: ref.name, attempt: String(ref.producer.attempt) });
  if (ref.producer.item_index != null) query.set('item', String(ref.producer.item_index));
  if (ref.producer.iteration_index != null) query.set('iteration', String(ref.producer.iteration_index));
  if (ref.path !== undefined) query.set('path', ref.path);
  return query;
}
