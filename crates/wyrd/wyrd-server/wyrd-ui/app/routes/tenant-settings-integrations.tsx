import { useState } from 'react';
import { Link, useLoaderData, useRevalidator, type LoaderFunctionArgs } from 'react-router';
import { isHttpError } from '$lib/server/http';
import type { CardTypes } from 'wyrd-ai';
import { read } from '$lib/server/admin';
import { safeProblem } from '$lib/server/problem';
import type { ShownProblem } from '~/components/observe/Console';
import { BODY, CONTROL } from '~/components/repositories/parts';
import { Refusal } from '~/components/settings/Refusal';
import { Mark, Pill, ROWS, Refused, Row } from '~/components/settings/parts';
import { Button, PageHeader, Section } from '~/components/ui/primitives';
import { requireTenantSession } from '~/server/session';

/** The tenant's integrations as this session reads them: the GitHub connection's state, or its safe problem. */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session } = await requireTenantSession(params.tenantKey ?? '', request);
  const tenant = { key: session.tenantKey, name: session.tenantName };
  try {
    const github = await read<CardTypes.GithubConnectionView>(session, '/integrations/github');
    return { tenant, viewer: session.principalId, github: github.state, problem: null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { tenant, viewer: session.principalId, github: null, problem: safeProblem(cause) as ShownProblem };
  }
}

const STATE = { active: ['ok', 'Connected'], suspended: ['warn', 'Suspended'], not_connected: ['off', 'Not connected'] } as const;

/**
 * Settings → Integrations: the services this workspace reads from. Connect
 * asks the GitHub connection endpoint for GitHub's URL and continues there in
 * this tab; managing or disconnecting happens on the GitHub page.
 */
export default function TenantSettingsIntegrations() {
  const data = useLoaderData<typeof loader>();
  const revalidator = useRevalidator();
  const github = `/t/${encodeURIComponent(data.tenant.key)}/settings/integrations/github`;
  const [pending, setPending] = useState(false);
  const [refused, setRefused] = useState<ShownProblem | null>(null);

  /** One request per press; GitHub's own pages finish the connection. */
  async function connect() {
    if (pending) return;
    setPending(true);
    const response = await fetch(`${github}/connection`, { method: 'POST' }).catch(() => undefined);
    const body = (await response?.json().catch(() => null)) as ({ authorization_url?: unknown } & Partial<ShownProblem>) | null;
    if (response?.ok && typeof body?.authorization_url === 'string' && /^https?:\/\//.test(body.authorization_url)) return window.location.assign(body.authorization_url);
    setPending(false);
    setRefused(body?.code ? (body as ShownProblem) : { code: 'WYRD_SPEC_500_INTERNAL', title: 'The request did not reach the server.', remediation: 'Please try again later.' });
    await revalidator.revalidate();
  }

  return (
    <>
      <title>{`Integrations · ${data.tenant.name} · Wyrd`}</title>
      <PageHeader title="Integrations" description={`Services ${data.tenant.name} reads from.`} />
      <div className={BODY}>
        {refused && <Refused problem={refused} />}
        {data.problem && <Refusal problem={data.problem} action="Manage integrations" />}

        <Section padded={false} aria-label="Integrations">
          <div className={ROWS}>
            <Row
              title={
                <span className="flex items-center gap-2">
                  <Mark method="github" />
                  GitHub
                </span>
              }
              detail="Read repositories and report Verifier results on pull requests."
            >
              {data.github ? (
                <>
                  <Pill tone={STATE[data.github][0]} label={STATE[data.github][1]} />
                  {data.github === 'not_connected' ? (
                    <Button type="button" variant="primary" disabled={pending} aria-busy={pending || undefined} onClick={() => void connect()}>
                      {pending ? 'Connecting…' : 'Connect GitHub'}
                    </Button>
                  ) : (
                    <Link className={CONTROL} to={github}>
                      Manage
                    </Link>
                  )}
                </>
              ) : (
                <Link className={CONTROL} to={github}>
                  Open
                </Link>
              )}
            </Row>
          </div>
        </Section>
      </div>
    </>
  );
}
