import { useState } from 'react';
import { copyText, type CopyState } from '@/lib/components/CodeSample';
import { withBase } from '@/lib/site';

/**
 * The page's update date: the day of the last commit that changed its source,
 * shown in words and carried machine-readably on the `<time>`.
 */
export function PageUpdated({ date }: { date: string }) {
  const words = new Date(`${date}T00:00:00Z`).toLocaleDateString('en-US', { dateStyle: 'long', timeZone: 'UTC' });
  return (
    <p className="page-updated">
      Last updated <time dateTime={date}>{words}</time>
    </p>
  );
}

/**
 * Hand a page to an agent: copy its plain-Markdown twin (the `<slug>.md` file
 * the build writes beside the page, with every embedded source expanded), or
 * open that file. A failed download reports `Copy failed`.
 */
export function PageActions({ slug }: { slug: string }) {
  const [state, setState] = useState<CopyState>('Copy');
  const href = withBase(`/${slug}.md`);

  async function copy(): Promise<void> {
    const response = await fetch(href).catch(() => undefined);
    setState(response?.ok ? await copyText(await response.text()) : 'Copy failed');
    setTimeout(() => setState('Copy'), 1600);
  }

  return (
    <div className="page-actions">
      <button type="button" data-state={state} onClick={copy}>
        <span aria-live="polite">{state === 'Copy' ? 'Copy Markdown' : state}</span>
      </button>
      <a href={href}>View as Markdown</a>
    </div>
  );
}
