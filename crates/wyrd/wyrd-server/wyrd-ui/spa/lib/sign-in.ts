/** Which step of Settings › Sign-in changes a company connection; the one owner of replacement eligibility. */
import type { HumanConnectionView, HumanConnectionsResponse } from '@spa/generated/contracts';

/** The open setup step. `candidate` shows the staged connection's test or activation, whichever it needs next. */
export type Setup = 'register' | 'connection' | 'candidate';

/**
 * The setup step that changes `view`, or `null` when there is none. A workspace
 * stages one connection at a time: the staged one is continued, and the active
 * one can be replaced only while nothing is staged.
 */
export function changeStep({ candidate }: HumanConnectionsResponse, view: HumanConnectionView): Setup | null {
  if (!candidate) return 'connection';
  return candidate.id === view.id ? 'candidate' : null;
}
