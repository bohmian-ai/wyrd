import { useEffect, useRef } from 'react';
import { useFetcher } from 'react-router';
import { Button } from '~/components/ui/primitives';
import type { GatewayActed } from '~/routes/tenant-settings-gateway';

/**
 * One more page of a select's choices: a bounded read after the last entry it
 * shows, appended in place without reloading the page. A refusal is shown
 * beside the button and nothing is appended. `T` is the item type the named
 * list's owner answers.
 */
export function More<T>({ list, after, label, onpage }: { list: 'overview' | 'controls' | 'principals'; after: string; label: string; onpage: (items: T[], next: string | null) => void }) {
  const fetcher = useFetcher<GatewayActed>();
  const page = useRef(onpage);
  page.current = onpage;
  useEffect(() => {
    const more = fetcher.data?.more;
    if (more) page.current(more.items as T[], more.next);
  }, [fetcher.data]);
  const problem = fetcher.data && !fetcher.data.more ? (fetcher.data.problem?.title ?? 'Not loaded') : null;

  return (
    <fetcher.Form className="flex items-center gap-2" method="post">
      <input type="hidden" name="intent" value="more" />
      <input type="hidden" name="list" value={list} />
      <input type="hidden" name="after" value={after} />
      <Button type="submit" disabled={fetcher.state !== 'idle'} data-testid={`more-${list}`}>
        {label}
      </Button>
      {problem && (
        <span role="status" className="text-[12.5px] text-[var(--danger-text)]">
          <span aria-hidden="true">⊘</span> {problem}
        </span>
      )}
    </fetcher.Form>
  );
}
