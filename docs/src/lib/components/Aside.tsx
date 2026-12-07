import { Callout } from 'fumadocs-ui/components/callout';
import type { ReactNode } from 'react';

export type AsideType = 'note' | 'tip' | 'caution' | 'danger';

const CALLOUT = { note: 'info', tip: 'info', caution: 'warn', danger: 'error' } as const;

/**
 * Callout. `type` sets the rule color and the icon before the label, so
 * meaning never rests on color alone. Content
 * may still author `data-variant="not"`, which reads as caution. The label
 * defaults to the capitalized type.
 */
export function Aside({
  title,
  type,
  children,
  ...rest
}: {
  title?: string;
  type?: AsideType;
  children?: ReactNode;
  'data-variant'?: string;
}) {
  const resolved = type ?? (rest['data-variant'] === 'not' ? 'caution' : 'note');
  return (
    <Callout className="aside" data-type={resolved} type={CALLOUT[resolved]} title={title ?? resolved[0].toUpperCase() + resolved.slice(1)}>
      {children}
    </Callout>
  );
}

/**
 * Numbered procedure. Each direct `<li>` child is one step, drawn as a
 * numbered node on a 1px spine (`.wyrd-steps` in docs.css).
 */
export function Steps({ children }: { children?: ReactNode }) {
  return <ol className="wyrd-steps">{children}</ol>;
}
