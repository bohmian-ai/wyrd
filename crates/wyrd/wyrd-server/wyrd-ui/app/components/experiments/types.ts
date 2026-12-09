/**
 * Props shared by the Experiment workspace's views. The URL state, the batch
 * executor and the Run cache are the host's (`~/lib/experiment-host`); a view
 * receives them and never names a route, a fetch or a credential.
 */
import type { CardRef, CardTypes } from 'wyrd-ai';
import type { Problem } from 'wyrd-ai-ui/contract';
import type { ExperimentExecutor, ExperimentReadResult, ExperimentTab, ExperimentUrlState } from '~/lib/experiment-host';

export type { ExperimentExecutor, ExperimentReadResult, ExperimentTab, ExperimentUrlState };

/** A read's outcome as a view holds it: not yet answered, answered, or refused. */
export type ReadState<T> = { readonly state: 'loading' } | { readonly state: 'ready'; readonly data: T } | { readonly state: 'error'; readonly problem: Problem };

/** The Experiment version the workspace describes, with its server-minted UID. */
export type ExperimentCard = CardRef & { readonly uid: string };

/** Moving the workspace: a patch of URL state, as a link target and as a navigation. */
export interface Navigation {
  /** The URL a link to `patch` points at, so every move is a real link. */
  readonly href: (patch: Partial<ExperimentUrlState>) => string;
  /** Apply `patch` to the URL state. */
  readonly go: (patch: Partial<ExperimentUrlState>) => void;
}

/** What every view receives: the state it renders, how it moves, and how it reads. */
export interface ViewProps extends Navigation {
  readonly experiment: ExperimentCard;
  readonly state: ExperimentUrlState;
  readonly executor: ExperimentExecutor;
  /** Increments when the reader asks for fresh data; views read again on change. */
  readonly refresh: number;
}

/**
 * The selected Run and the Runs compared with it, as loaded: listing
 * summaries by default, full records (registered Cards, hardware state) for
 * the views that show them.
 */
export interface RunContext<R extends CardTypes.RunSummary = CardTypes.RunSummary> {
  /** The selected Run. */
  readonly run: R;
  /** The selected Run, then each compared Run, in comparison order. */
  readonly set: readonly R[];
}

/** The artifact route's URL of one stored file: its attachment download, or with `inline` the bounded preview bytes. */
export type ArtifactHref = (artifactUid: string, relativePath: string, inline?: boolean) => string;
