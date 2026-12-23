/**
 * Pure browser-safe Experiment presentation formatters using generated
 * `wyrd-spec` contracts. Contains no executor or SQL orchestration.
 */
import type { CardRef, ParameterValue } from '@spa/generated/contracts';

/** A recorded parameter's type label, or `'not recorded'` when absent. */
export function parameterType(value: ParameterValue | undefined): string {
  return value?.type ?? 'not recorded';
}

/**
 * A recorded parameter's value as text; JSON values are compact JSON,
 * boolean `false` and numeric `0` render verbatim, and absent values say so.
 */
export function parameterText(value: ParameterValue | undefined): string {
  if (value === undefined) return 'not recorded';
  return value.type === 'json' ? JSON.stringify(value.value) : String(value.value);
}

/** Format an exact Card reference as `name@version`. */
export function cardLabel(ref: Pick<CardRef, 'name' | 'version'>): string {
  return `${ref.name}@${ref.version}`;
}
