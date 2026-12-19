/**
 * Browser-safe TypeScript projections of canonical `wyrd-spec` browser auth
 * and Account wire contracts. Neither host imports the runtime `wyrd-ai` SDK
 * through this module; compatibility with generated `wyrd-ai` types is pinned
 * by unit type assertions in tests.
 */

/** A shared social sign-in provider (`wyrd_spec::SocialProvider`). */
export type SocialProvider = 'google' | 'github';

/** How a human Account signs in (`wyrd_spec::AccountAuthentication`). */
export type AccountAuthentication = 'password' | 'sso' | 'google' | 'github';

/** Principal kind discriminator (`wyrd_spec::PrincipalKindTag`). */
export type PrincipalKindTag = 'global_admin' | 'tenant_admin' | 'user' | 'service' | 'system';

/** The sign-in methods advertised by `GET /auth/browser/methods` (`LoginMethodsResponse`). */
export type LoginMethods = {
  readonly password: boolean;
  readonly company_sso: boolean;
  readonly providers: readonly SocialProvider[];
  readonly signup: boolean;
  readonly local_signup: boolean;
  readonly email_discovery: boolean;
  readonly password_reset: boolean;
  readonly email_verification_required: boolean;
  readonly signup_providers: readonly SocialProvider[];
  /** Configured signup challenge's public Turnstile site key; absent without one. */
  readonly signup_challenge_site_key?: string;
};

/** Safe metadata of the session credential backing a live browser session. */
export type BrowserCredential = {
  readonly id: string;
  readonly kind: string;
};

/** Safe metadata of one live tenant browser session (`wyrd_spec::BrowserSessionView`). */
export type BrowserSessionView = {
  readonly tenant: string;
  readonly tenant_id: string;
  readonly tenant_name: string;
  readonly principal_id: string;
  readonly principal_kind: PrincipalKindTag;
  readonly username: string | null;
  readonly credential?: BrowserCredential;
  readonly permissions: readonly string[];
  readonly expires_at: string;
};

/** Envelope returned by `GET /auth/browser/session` (`wyrd_spec::BrowserSessionsResponse`). */
export type BrowserSessionsResponse = {
  readonly sessions: readonly BrowserSessionView[];
};

/** Authenticated human profile (`wyrd_spec::CurrentUserProfile`). */
export type CurrentUserProfile = {
  readonly authentication: AccountAuthentication;
  readonly display_name: string | null;
  readonly email: string | null;
  readonly permissions: readonly string[];
  readonly principal_id: string;
  readonly principal_kind: PrincipalKindTag;
  readonly tenant: string;
  readonly tenant_id: string;
  readonly username: string | null;
};

/** Metadata of one API key (`wyrd_spec::CredentialMetadata`). Never carries a secret. */
export type CredentialMetadata = {
  readonly created_at: string;
  readonly expires_at: string | null;
  readonly id: string;
  readonly last_used_at: string | null;
  readonly name?: string;
  readonly permission_ceiling?: readonly string[];
  readonly prefix: string;
  readonly revoked_at: string | null;
};

/** Cursor-paginated credential metadata page (`wyrd_spec::CredentialListResponse`). */
export type CredentialListResponse = {
  readonly credentials: readonly CredentialMetadata[];
  readonly next_cursor?: string;
};

/** One-time API key issuance answer (`wyrd_spec::IssuedCredential`). */
export type IssuedCredential = {
  readonly credential: string;
  readonly id: string;
};
