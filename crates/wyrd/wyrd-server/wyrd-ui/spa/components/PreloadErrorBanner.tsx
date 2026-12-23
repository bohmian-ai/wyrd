/**
 * Accessible recovery banner shown on `vite:preloadError` (e.g. after a new
 * server build replaces hashed chunks). Offers a manual Reload button at the
 * current URL while leaving any dirty form inputs mounted and intact.
 * Never triggers an automatic reload loop.
 */
import { useEffect, useState } from 'react';
import { Button, Notice } from '@spa/components/ui/core';

export function PreloadErrorBanner() {
  const [stale, setStale] = useState(false);

  useEffect(() => {
    function handlePreloadError(event: Event) {
      event.preventDefault();
      setStale(true);
    }
    window.addEventListener('vite:preloadError', handlePreloadError);
    return () => window.removeEventListener('vite:preloadError', handlePreloadError);
  }, []);

  if (!stale) return null;

  return (
    <div
      role="region"
      aria-label="Application update available"
      className="fixed bottom-8 right-4 z-50 w-[calc(100vw-2rem)] max-w-[400px]"
    >
      <Notice
        tone="warn"
        title="A newer version of Wyrd is available"
        detail="Your current inputs are still on this page. Save or copy anything you need, then reload to continue."
      >
        <div className="flex gap-2 pt-1">
          <Button type="button" variant="primary" size="xs" onClick={() => window.location.reload()}>
            Reload
          </Button>
          <Button type="button" size="xs" onClick={() => setStale(false)}>
            Dismiss
          </Button>
        </div>
      </Notice>
    </div>
  );
}
