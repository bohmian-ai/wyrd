/**
 * One typed action control. The host reports each action's state: `pending`
 * disables the control so an intent is never sent twice, and a refusal or
 * failure stays visible beside it until the next attempt.
 */
import type { ActionState } from '../contract.js';
import ActionNote from './ActionNote.js';
import './ActionButton.css';

interface Props {
  label: string;
  state?: ActionState;
  /** `primary` is the one strong action on a surface; `link` sits in a panel head. */
  variant?: 'primary' | 'secondary' | 'link';
  /** A decorative glyph before the label, such as ⧉ for copy; hidden from assistive tech. */
  lead?: string;
  /** A decorative glyph after the label, such as ↗ for navigation away; hidden from assistive tech. */
  icon?: string;
  disabled?: boolean;
  onclick: () => void;
}

export default function ActionButton({ label, state, variant = 'secondary', lead, icon, disabled = false, onclick }: Props) {
  const pending = state?.state === 'pending';
  const blocked = disabled || pending || state?.state === 'unavailable';
  return (
    <span className="wyrd-action-button">
      <button
        type="button"
        className={`wyrd-action-button-control wyrd-action-button-${variant}`}
        disabled={blocked}
        aria-busy={pending ? 'true' : undefined}
        onClick={onclick}
      >
        {lead && (
          <span className="wyrd-action-button-lead" aria-hidden="true">
            {lead}
          </span>
        )}
        {pending ? `${label}…` : label}
        {icon && (
          <span className="wyrd-action-button-icon" aria-hidden="true">
            {icon}
          </span>
        )}
      </button>
      <ActionNote state={state} />
    </span>
  );
}
