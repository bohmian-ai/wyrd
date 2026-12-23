import { HomeLayout } from 'fumadocs-ui/layouts/home';
import type { Route } from './+types/home';
import { Landing } from '@/lib/components/Landing';
import { layoutOptions, SiteFooter } from '@/lib/components/Shell';
import { landingData } from '@/lib/landing.server';
import { landingMeta } from '@/lib/seo';

// The landing page. Its example slices are highlighted once, at build time.
export const loader = () => landingData();

export const meta = () => landingMeta();

export default function Home({ loaderData }: Route.ComponentProps) {
  return (
    <HomeLayout {...layoutOptions()}>
      <div id="content">
        <Landing data={loaderData} />
      </div>
      <SiteFooter />
    </HomeLayout>
  );
}
