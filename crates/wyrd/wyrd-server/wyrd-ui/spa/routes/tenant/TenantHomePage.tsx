/**
 * Canonical workspace Home destination (`/t/$tenantKey`).
 * Renders authenticated workspace identity and quick Account access without
 * redirecting to Account or fabricating unmigrated Verify/Home data.
 */
import { Link } from '@tanstack/react-router';
import { Row } from '@spa/components/settings/controls';
import { PageHeader, Section } from '@spa/components/ui/core';
import { useTenantSession } from './TenantLayout';

export default function TenantHomePage() {
  const session = useTenantSession();
  const base = `/t/${encodeURIComponent(session.tenant)}`;

  return (
    <>
      <PageHeader title={session.tenant_name} description={`Workspace · ${session.tenant}`} />
      <div className="grid max-w-[920px] gap-4 p-6">
        <Section title="Workspace" padded={false}>
          <div className="divide-y divide-[var(--border-soft)]">
            <Row title="Slug" detail="Canonical identifier for this workspace.">
              <code className="font-mono text-[12px] text-[var(--muted)]">{session.tenant}</code>
            </Row>
            <Row title="Your account" detail="Profile, password, recovery email, personal API keys, and workspace switching.">
              <Link
                to={`${base}/settings/account`}
                className="inline-flex h-8 items-center justify-center rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-3 text-[13px] font-medium text-[var(--text)] no-underline hover:bg-[var(--surface-hover)]"
              >
                Open Account
              </Link>
            </Row>
          </div>
        </Section>
      </div>
    </>
  );
}
