import { consoleChange } from '$lib/server/auth/platform-sessions';
import { field } from '$lib/server/form';
import type { Actions, PageServerLoad } from './$types';

/** Rust's deployment login settings; the challenge secret is write-only and never read. */
type LoginSettings = {
  password_enabled: boolean;
  signup_enabled: boolean;
  signup_workspace_cap: number;
  signup_challenge: { site_key: string } | null;
};

/** `GET /platform/overview`: the deployment at a glance, counted by the server. */
type Overview = {
  active_workspaces: number;
  providers_enabled: number;
  providers_total: number;
  mail_relay_configured: boolean;
  login_settings: LoginSettings;
};

/**
 * The deployment at a glance in one read: active workspaces, the shared
 * sign-in providers and the mail relay, plus the login and signup settings
 * this page edits.
 */
export const load: PageServerLoad = async ({ locals }) => {
  const overview = await locals.platformSession!.json<Overview>('GET', '/overview');
  return {
    workspaces: overview.active_workspaces,
    providers: { enabled: overview.providers_enabled, total: overview.providers_total },
    relay: overview.mail_relay_configured,
    settings: overview.login_settings
  };
};

export const actions: Actions = {
  /** Replace the login settings; Rust demands fresh proof. A blank challenge secret keeps the stored one. */
  save: ({ request, locals }) =>
    consoleChange(async () => {
      const form = await request.formData();
      const secret = form.get('secret') ? field(form, 'secret', 1024) : undefined;
      await locals.platformSession!.change('PUT', '/login-settings', {
        password_enabled: form.get('password_enabled') === 'on',
        signup_enabled: form.get('signup_enabled') === 'on',
        signup_workspace_cap: Number(field(form, 'signup_workspace_cap', 5)),
        signup_challenge: form.get('challenge') === 'on' ? { site_key: field(form, 'site_key', 512).trim(), ...(secret ? { secret } : {}) } : null
      });
      return { notice: 'Login and signup settings saved.' };
    })
};
