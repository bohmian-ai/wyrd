/** Recorded attributes as a flat monospace list, shared by the log and span inspectors. */
import { CodeBlock } from '@spa/components/ui/CodeBlock';
import { KeyValueList } from '@spa/components/ui/core';
import type { JsonValue } from '@spa/generated/contracts';

/** A JSON object as one row per key; any other shape is shown as recorded. */
export function JsonFields({ value, empty }: { readonly value: JsonValue | undefined; readonly empty: string }) {
  if (value === undefined || value === null) return <p className="m-0 text-[13px] text-[var(--muted)]">{empty}</p>;
  if (typeof value !== 'object' || Array.isArray(value)) {
    return <CodeBlock code={JSON.stringify(value, null, 2)} language="json" copyable />;
  }
  const entries = Object.entries(value);
  if (entries.length === 0) return <p className="m-0 text-[13px] text-[var(--muted)]">{empty}</p>;
  return (
    <KeyValueList
      items={entries.map(([key, field]) => ({
        label: <span className="[overflow-wrap:anywhere]">{key}</span>,
        value: typeof field === 'string' ? field || '""' : JSON.stringify(field),
      }))}
      className="gap-y-[9px] font-mono text-[12px] leading-[1.5] [&>div]:grid-cols-[minmax(96px,42%)_minmax(0,1fr)]"
    />
  );
}
