/**
 * `$lib/query-host` takes its range type from the Svelte host's time picker.
 * The React host's picker commits the same range, so the type comes from it.
 */
declare module '*.svelte' {
  export type PickedRange = import('~/components/TimePicker').PickedRange;
  export type Zone = import('~/components/TimePicker').Zone;
}
