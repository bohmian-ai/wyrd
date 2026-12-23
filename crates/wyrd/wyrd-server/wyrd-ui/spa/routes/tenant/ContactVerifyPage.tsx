/** Initiating-browser recovery email proof verification (`/t/$tenantKey/contact/verify`). */
import { useState } from 'react';
import { useParams } from '@tanstack/react-router';
import { PROBLEMS, isProblem, verifyContactProof } from '@spa/lib/onboarding';
import { Done, Proof, WIDE } from '@spa/components/onboarding';

export default function ContactVerifyPage() {
  const { tenantKey } = useParams({ strict: false }) as { tenantKey: string };
  const base = `/t/${encodeURIComponent(tenantKey)}`;
  const account = `${base}/settings/account`;
  const [signedOut, setSignedOut] = useState(false);

  async function verify(proof: string) {
    const issue = await verifyContactProof(tenantKey, proof);
    setSignedOut(isProblem(issue, PROBLEMS.signedOut));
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
