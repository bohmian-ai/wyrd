/** Initiating-browser recovery email proof verification (`/t/$tenantKey/contact/verify`). */
import { useState } from 'react';
import { useParams } from '@tanstack/react-router';
import { PROBLEMS, PROOF_REFUSALS, auth, refusal } from '$lib/onboarding';
import { Done, Proof, WIDE } from '../../components/EntryLayout';

export default function ContactVerifyPage() {
  const { tenantKey } = useParams({ strict: false }) as { tenantKey: string };
  const base = `/t/${encodeURIComponent(tenantKey)}`;
  const account = `${base}/settings/account`;
  const [signedOut, setSignedOut] = useState(false);

  async function verify(proof: string) {
    const answer = await auth('/auth/browser/email/verify', { tenant: tenantKey, proof });
    if (answer.status === 204) return null;
    const issue = refusal(answer, { ...PROOF_REFUSALS, WYRD_AUTH_401_INVALID_TOKEN: PROBLEMS.signedOut });
    setSignedOut(issue === PROBLEMS.signedOut);
    return issue;
  }

  return (
    <Proof
      heading="Verify your recovery email"
      doneHeading="Recovery email verified"
      eyebrow={`tenant · ${tenantKey}`}
      verify={verify}
      restart={signedOut ? [`${base}/login`, `Sign in to ${tenantKey}`] : [account, 'Back to account']}
    >
      <Done>Password reset codes for your {tenantKey} account now go to this address. A previous recovery email was told of the change.</Done>
      <a className={WIDE} href={account}>
        Back to account
      </a>
    </Proof>
  );
}
