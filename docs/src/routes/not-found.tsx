import { NotFound } from '@/lib/components/Shell';
import { notFoundMeta } from '@/lib/seo';

// Prerendered to the 404.html the static host serves for any unknown URL.
export const meta = () => notFoundMeta();

export default function NotFoundRoute() {
  return <NotFound message="No page is published at this address." />;
}
