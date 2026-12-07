/**
 * View documents: validation, the `WyrdView` renderer, `mountView` for
 * non-React hosts, and `remoteLoader` for hosts that load through a BFF.
 * Browser-safe: no credential and no Node SDK import.
 */
import './theme.css';
import { createElement } from 'react';
import { createRoot } from 'react-dom/client';
import { wyrdProblem, type ActionIntent, type ActionState, type Executor, type Problem } from './contract.js';
import { inputProblem, type ComponentName, type ComponentProps } from './loaders.js';
import { ViewDocumentSchema, type AbsoluteRange, type ViewDocument } from './schemas.js';
import WyrdView from './WyrdView.js';

export { WyrdView, ViewDocumentSchema };
export type { ViewDocument };

/** Loads one validated panel under the view's resolved range. */
export type PanelLoader = (
  component: ComponentName,
  input: unknown,
  context: { readonly range: AbsoluteRange; readonly signal: AbortSignal }
) => Promise<ComponentProps[ComponentName] | Problem>;

/** Performs one validated host-navigation intent from the panel `panelId`; resolves to its outcome. */
export type ViewActionHandler = (intent: ActionIntent, panelId: string) => Promise<ActionState | void> | ActionState | void;

/** Props of `WyrdView`, and the options of {@link mountView}. */
export interface WyrdViewProps {
  /** An untrusted view document. */
  readonly doc: unknown;
  /** Runs reads in this process; ignored when `load` is given. */
  readonly executor?: Executor;
  /** Loads one panel elsewhere, such as through a BFF. */
  readonly load?: PanelLoader;
  /** Performs host-navigation intents; absent, those actions are unavailable. */
  readonly onaction?: ViewActionHandler;
  /** Forces a mode; absent, the host's `[data-mode]` applies. */
  readonly mode?: 'light' | 'dark';
  /** Receives the whole document after each completed layout edit; absent, the layout is fixed. */
  readonly onlayout?: (doc: ViewDocument) => void;
}

/** Validate a view document's structure; panel inputs are validated per panel at load. */
export function validateView(doc: unknown): ViewDocument | Problem {
  const parsed = ViewDocumentSchema.safeParse(doc);
  return parsed.success ? parsed.data : inputProblem('View', parsed.error.issues[0]);
}

/**
 * Render a view document into `target` from any DOM host; `destroy` aborts loads and removes it.
 * The view is appended in a layout-neutral box, so whatever `target` already holds stays.
 */
export function mountView(target: HTMLElement, props: WyrdViewProps): { destroy(): void } {
  const box = target.appendChild(document.createElement('div'));
  box.style.display = 'contents';
  const root = createRoot(box);
  root.render(createElement(WyrdView, props));
  return {
    destroy: () => {
      root.unmount();
      box.remove();
    }
  };
}

/**
 * Load panels through a host endpoint such as the BFF's `POST /t/<tenant>/ui/load`.
 * The browser sends only the panel and range; the endpoint holds the session.
 */
export function remoteLoader(url: string, fetcher: typeof fetch = fetch): PanelLoader {
  return async (component, input, { range, signal }) => {
    const response = await fetcher(url, {
      method: 'POST',
      headers: { 'content-type': 'application/json', accept: 'application/json' },
      body: JSON.stringify({ component, input, range }),
      signal
    });
    const body = (await response.json()) as ComponentProps[ComponentName] | Problem;
    if (response.ok) return body;
    return 'code' in body ? body : wyrdProblem('upstream', `The panel endpoint answered ${response.status}`);
  };
}
