import { verifySignup } from '$lib/onboarding';
import { Done, Proof, WIDE_PRIMARY } from '~/components/onboarding';

export const meta = () => [{ title: 'Confirm your email · Wyrd' }];

/** The page a signup email's link opens: Rust holds the proof and sets this browser's completion cookie. */
export default function SignupVerify() {
  return (
    <Proof heading="Confirm your email" doneHeading="Email confirmed" verify={verifySignup} restart={['/signup', 'Start again']}>
      <Done>This browser can now create your workspace for the next five minutes.</Done>
      <a className={WIDE_PRIMARY} href="/signup/workspace">
        Name your workspace
      </a>
    </Proof>
  );
}
