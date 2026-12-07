/**
 * The visible outcome of one host action beside its control: a refusal or
 * failure with its stable code, an unavailable reason, or a success message.
 * Pending shows nothing here; the control itself reports it.
 */
import type { ActionState } from '../contract.js';
import './ActionNote.css';

function noteOf(state: ActionState | undefined): string | undefined {
  switch (state?.state) {
    case 'denied':
    case 'error':
      return `${state.problem.title} (${state.problem.code})`;
    case 'unavailable':
      return state.reason;
    case 'success':
      return state.message;
    default:
      return undefined;
  }
}

export default function ActionNote({ state }: { state?: ActionState }) {
  const note = noteOf(state);
  if (!note) return null;
  return (
    <span className="wyrd-action-note" data-state={state?.state} role={state?.state === 'success' ? 'status' : 'alert'}>
      {note}
    </span>
  );
}
