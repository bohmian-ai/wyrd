/** One navigation as `navigation` describes it: a real link where the host routes the intent, else a button that emits it. Internal. */
import type { ReactNode } from 'react';
import type { navigation } from '../contract.js';

interface Props {
  /** What `navigation` returned for the intent. */
  to: ReturnType<typeof navigation>;
  className?: string;
  title?: string;
  'aria-label'?: string;
  'aria-busy'?: 'true';
  'aria-current'?: 'page' | 'true';
  children?: ReactNode;
}

export default function Nav({ to, children, ...attrs }: Props) {
  const target = to.attrs;
  const href = 'href' in target ? target.href : undefined;
  if (href) {
    return (
      <a {...attrs} href={href}>
        {children}
      </a>
    );
  }
  return (
    <button {...attrs} type="button" disabled={'disabled' in target ? target.disabled : undefined} onClick={'onclick' in target ? target.onclick : undefined}>
      {children}
    </button>
  );
}
