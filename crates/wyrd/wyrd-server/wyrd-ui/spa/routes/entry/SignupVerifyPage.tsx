/** Signup email proof confirmation (`/signup/verify`). */
import { verifySignup } from '@spa/lib/onboarding';
import { Done, Proof, WIDE_PRIMARY } from '@spa/components/onboarding';

export default function SignupVerifyPage() {
  return (
    <Proof heading="Confirm your email" doneHeading="Email confirmed" verify={verifySignup} restart={['/signup', 'Start again']}>
      <Done>This browser can now create your workspace for the next five minutes.</Done>
      <a className={WIDE_PRIMARY} href="/signup/workspace">
        Name your workspace
      </a>
    </Proof>
  );
}
