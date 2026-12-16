import { useState } from 'react';
import { useParams } from 'react-router';
import { PROBLEMS, PROOF_REFUSALS, auth, refusal } from '$lib/onboarding';
import { Done, Proof, WIDE } from '~/components/onboarding';

export const meta = ({ params }: { params: { tenantKey?: string } }) => [{ title: `Verify your recovery email · ${params.tenantKey ?? ''} · Wyrd` }];

/**
 * The page a recovery-contact link opens. It needs this tenant's session in
 * this browser, so it sits outside the tenant layout: a signed-out visitor
 * sees why instead of being redirected away from the link.
 */
export default function TenantContactVerify() {
  const tenant = useParams().tenantKey ?? '';
  const base = `/t/${encodeURIComponent(tenant)}`;
  const account = `${base}/settings/account`;
  const [signedOut, setSignedOut] = useState(false);

  async function verify(proof: string) {
    const answer = await auth('/auth/browser/email/verify', { tenant, proof });
    if (answer.status === 204) return null;
    const issue = refusal(answer, { ...PROOF_REFUSALS, WYRD_AUTH_401_INVALID_TOKEN: PROBLEMS.signedOut });
    setSignedOut(issue === PROBLEMS.signedOut);
    return issue;
  }

  return (
    <Proof
      heading="Verify your recovery email"
      doneHeading="Recovery email verified"
      eyebrow={`tenant · ${tenant}`}
      verify={verify}
      restart={signedOut ? [`${base}/login`, `Sign in to ${tenant}`] : [account, 'Back to account']}
    >
      <Done>Password reset codes for your {tenant} account now go to this address. A previous recovery email was told of the change.</Done>
      <a className={WIDE} href={account}>
        Back to account
      </a>
    </Proof>
  );
}
