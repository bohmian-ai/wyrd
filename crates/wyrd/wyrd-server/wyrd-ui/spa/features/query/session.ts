/**
 * What Bifrost remembers in this tab while the reader moves between its views
 * and the rest of the console: unsaved edits, the insertion point, the last
 * result, the selected table and what was opened. It is never stored.
 *
 * It belongs to the active `QueryClient`, which every identity change discards,
 * and within one to a workspace and account.
 */
import { useSyncExternalStore } from 'react';
import { useQueryClient, type QueryClient } from '@tanstack/react-query';
import type {
  AnalyticsAsset,
  AnalyticsExecution,
  ExecuteAnalyticsRequest,
  QueryDefinition,
  QueryParam,
} from '@spa/generated/contracts';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';
import {
  NEW_TARGET,
  targetKey,
  type ChartSketch,
  type QueryRouteSearch,
  type TableName,
  type WorkbenchDefinition,
  type WorkbenchTarget,
} from './definition';

/** The definition on screen, with the exact revision it was opened from. */
export interface OpenedDefinition {
  readonly asset: AnalyticsAsset | null;
  readonly referenced: QueryDefinition | null;
  readonly definition: WorkbenchDefinition;
}

/** What the reader changed on one target. */
export interface Draft {
  /** Null until the definition itself is edited. */
  readonly edit: OpenedDefinition | null;
  readonly variables: Readonly<Record<string, QueryParam>>;
  readonly service: string;
  readonly environment: string;
  readonly sketch: ChartSketch | null;
  /** Columns added from Tables, put at the insertion point when the Workbench next shows this target. */
  readonly inserts: readonly string[];
}

const EMPTY_DRAFT: Draft = { edit: null, variables: {}, service: '', environment: '', sketch: null, inserts: [] };
const unsaved = (draft: Draft) => draft.edit !== null || draft.inserts.length > 0;

export interface WorkbenchRun {
  readonly id: number;
  /** The displayed revision when it ran; null for a draft. */
  readonly revision: number | null;
  readonly request: ExecuteAnalyticsRequest;
  /** What decides the rows: the statement and its selections. */
  readonly basis: string;
  readonly startedAt: number;
}

export interface FinishedRun {
  readonly run: WorkbenchRun;
  readonly execution: AnalyticsExecution;
  /** From asking to having the answer, as this browser measured it. */
  readonly elapsedMs: number;
}

export interface OpenedAsset {
  readonly id: string;
  readonly title: string;
  readonly kind: WorkbenchDefinition['kind'];
}

/** The definition Resume draft returns to. */
export interface CurrentDraft {
  readonly target: WorkbenchTarget;
  readonly title: string;
  readonly kind: WorkbenchDefinition['kind'];
  readonly bounds: Pick<QueryRouteSearch, 'from' | 'to'>;
  /** Its SQL is a pinned query's, so columns cannot be inserted until it is detached. */
  readonly pinnedReference?: boolean;
}

const BLANK_DRAFT: CurrentDraft = { target: NEW_TARGET, title: 'Untitled query', kind: 'query', bounds: {} };

export interface QuerySessionState {
  readonly table: TableName | null;
  readonly columnFilter: string;
  readonly managed: boolean;
  readonly shownRows: number;
  readonly opened: readonly OpenedAsset[];
  /** Unsaved changes by target key. */
  readonly drafts: Readonly<Record<string, Draft>>;
  readonly current: CurrentDraft;
  /** The latest completed run and the target it belongs to. */
  readonly finished: { readonly key: string; readonly value: FinishedRun } | null;
}

const MAX_OPENED = 5;

export class QuerySession {
  #listeners = new Set<() => void>();
  state: QuerySessionState = {
    table: null,
    columnFilter: '',
    managed: false,
    shownRows: 500,
    opened: [],
    drafts: {},
    current: BLANK_DRAFT,
    finished: null,
  };
  /** Insertion points by target key; nothing renders from them. */
  readonly cursors = new Map<string, number>();

  readonly subscribe = (listener: () => void) => {
    this.#listeners.add(listener);
    return () => {
      this.#listeners.delete(listener);
    };
  };

  update(patch: Partial<QuerySessionState>) {
    this.state = { ...this.state, ...patch };
    for (const listener of this.#listeners) listener();
  }

  draft(key: string): Draft {
    return this.state.drafts[key] ?? EMPTY_DRAFT;
  }

  updateDraft(key: string, patch: Partial<Draft>) {
    this.update({ drafts: { ...this.state.drafts, [key]: { ...this.draft(key), ...patch } } });
  }

  /** Whether the current draft holds a change that is not saved. */
  get dirty(): boolean {
    return unsaved(this.draft(targetKey(this.state.current.target)));
  }

  /** Make the target on screen the current draft, unless that would hide unsaved work behind an unedited one. */
  show(shown: CurrentDraft) {
    const key = targetKey(shown.target);
    if (key !== targetKey(this.state.current.target) && this.dirty && !unsaved(this.draft(key))) return;
    this.update({ current: shown });
  }

  open(asset: OpenedAsset) {
    this.update({ opened: [asset, ...this.state.opened.filter((each) => each.id !== asset.id)].slice(0, MAX_OPENED) });
  }

  /** Drop everything held about an asset the reader can no longer read, at every revision. */
  forget(assetId: string) {
    const { opened, drafts, current, finished } = this.state;
    const about = (key: string) => {
      const target = JSON.parse(key) as WorkbenchTarget | null;
      return target?.source === 'saved' && target.id === assetId;
    };
    for (const key of this.cursors.keys()) if (about(key)) this.cursors.delete(key);
    this.update({
      opened: opened.filter(({ id }) => id !== assetId),
      drafts: Object.fromEntries(Object.entries(drafts).filter(([key]) => !about(key))),
      current: about(targetKey(current.target)) ? BLANK_DRAFT : current,
      finished: finished && about(finished.key) ? null : finished,
    });
  }
}

const sessions = new WeakMap<QueryClient, Map<string, QuerySession>>();

export function querySession(client: QueryClient, tenant: string, viewer: string): QuerySession {
  let owned = sessions.get(client);
  if (!owned) sessions.set(client, (owned = new Map()));
  const key = JSON.stringify([tenant, viewer]);
  let session = owned.get(key);
  if (!session) owned.set(key, (session = new QuerySession()));
  return session;
}

/** The signed-in reader's Bifrost session and what it holds now. */
export function useQuerySession(): readonly [QuerySession, QuerySessionState] {
  const client = useQueryClient();
  const { tenant, principal_id } = useTenantSession();
  const session = querySession(client, tenant, principal_id);
  return [session, useSyncExternalStore(session.subscribe, () => session.state)];
}
