/** Browser entry point for the embedded Wyrd TanStack SPA. */
import { StrictMode, useMemo, useSyncExternalStore } from 'react';
import { createRoot } from 'react-dom/client';
import { QueryClientProvider } from '@tanstack/react-query';
import { RouterProvider } from '@tanstack/react-router';
import '@fontsource/inter/400.css';
import '@fontsource/inter/500.css';
import '@fontsource/inter/600.css';
import '@fontsource/inter/700.css';
import '@fontsource/caprasimo/latin-400.css';
import '@fontsource/ibm-plex-mono/400.css';
import '@fontsource/ibm-plex-mono/500.css';
import '@fontsource/ibm-plex-mono/600.css';
import '~/app.css';
import { PreloadErrorBanner } from './components/PreloadErrorBanner';
import { SessionController } from './lib/session';
import { createSpaRouter } from './router';

const controller = new SessionController();

function App() {
  const version = useSyncExternalStore(
    (listener) => controller.subscribe(listener),
    () => controller.version,
    () => controller.version,
  );
  const router = useMemo(() => createSpaRouter(controller), []);
  // Swapping QueryClient on identity change immediately discards the previous cache.
  const queryClient = useMemo(() => controller.queryClient, [version]);

  return (
    <QueryClientProvider key={version} client={queryClient}>
      <RouterProvider router={router} />
      <PreloadErrorBanner />
    </QueryClientProvider>
  );
}

const container = document.getElementById('root');
if (!container) throw new Error('Missing #root element');
createRoot(container).render(
  <StrictMode>
    <App />
  </StrictMode>,
);
