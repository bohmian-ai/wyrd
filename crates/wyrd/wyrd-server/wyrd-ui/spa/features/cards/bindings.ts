/** The verification bindings one Card version declares, as its page lists and selects them. */
import type { CardRef, InlineableRef_for_Prompt, Reaction, Ref, ServiceSpec, TriggerSpec, VerificationBinding } from '@spa/generated/contracts';

export interface DeclaredBinding {
  /**
   * Names the binding inside its version: `refund-window@1.0.0`, after its
   * component's alias in a Service. A version declares a Verifier version
   * at most once per subject, so the key is unique there.
   */
  readonly key: string;
  /** The component it judges; null for the Card itself. */
  readonly alias: string | null;
  /** The exact Verifier; null for a reference registration did not resolve. */
  readonly verifier: CardRef | null;
  readonly name: string;
  readonly binding: VerificationBinding;
}

/** The exact version a registered reference names, or null for an unresolved one. */
export const exactRef = (ref: Ref | InlineableRef_for_Prompt): CardRef | null =>
  typeof ref === 'object' && 'version' in ref && 'name' in ref ? ref : null;

function declared(bindings: readonly VerificationBinding[] | undefined, alias: string | null): DeclaredBinding[] {
  return (bindings ?? []).map((binding) => {
    const verifier = exactRef(binding.verifier);
    const name = verifier
      ? verifier.name
      : typeof binding.verifier === 'string'
        ? binding.verifier
        : JSON.stringify(binding.verifier);
    const own = verifier ? `${name}@${verifier.version}` : name;
    return { key: alias === null ? own : `${alias}/${own}`, alias, verifier, name, binding };
  });
}

/** The bindings a Card declares for itself, in declaration order. */
export const ownBindings = (bindings: readonly VerificationBinding[] | undefined) => declared(bindings, null);

/** A Service's own bindings, then each component's, in declaration order. */
export const serviceBindings = (spec: ServiceSpec): DeclaredBinding[] => [
  ...ownBindings(spec.verified_by),
  ...(spec.components ?? []).flatMap((component) => declared(component.verified_by, component.alias)),
];

export const ACTIVATIONS = {
  explicit: 'Explicit only',
  schedule: 'Schedule',
  group_end: 'Group end',
  pull_request: 'Pull request',
} as const;
export type Activation = keyof typeof ACTIVATIONS;

/** What starts the binding; a binding with no `runs_on` runs only when asked. */
export const activationOf = (runsOn: TriggerSpec | null | undefined): Activation => runsOn?.kind ?? 'explicit';

/** The declared cadence in one line, with the time zone the scheduler uses. */
export function activationDetail(runsOn: TriggerSpec | null | undefined): string {
  switch (runsOn?.kind) {
    case 'schedule':
      return `${runsOn.cron} · ${runsOn.tz ?? 'UTC'}`;
    case 'group_end':
      return `${runsOn.after} after the last evidence`;
    case 'pull_request':
      return 'Open, non-draft pull requests';
    default:
      return 'Runs only when requested';
  }
}

/** Where a reaction goes → "returns-alerts" or "POST https://…". */
export const reactionTarget = (reaction: Reaction): string =>
  reaction.kind === 'destination' ? reaction.destination : `${reaction.method} ${reaction.url}`;
