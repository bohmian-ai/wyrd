/**
 * The signed-in principal's own `/principals/me`, read once per request: the
 * tenant layout and Account Settings load in parallel and share one read and
 * one profile snapshot. Nothing outlives the request.
 */
import type { CurrentUserProfile } from '$lib/browser-contracts';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { upstreamProblem, type WyrdProblem } from '$lib/server/problem';
import { oncePerRequest } from '~/server/cookies';

/** The profile, or the refusal `/principals/me` answered with. */
export type ProfileRead = { readonly ok: true; readonly profile: CurrentUserProfile } | { readonly ok: false; readonly problem: WyrdProblem };

/** Read `/principals/me` for this request, or join the read already started. */
export function currentProfile(session: BrowserSession): Promise<ProfileRead> {
  return oncePerRequest(`profile:${session.tenantKey}`, async (): Promise<ProfileRead> => {
    const response = await session.api('GET', '/principals/me');
    return response.ok ? { ok: true, profile: (await response.json()) as CurrentUserProfile } : { ok: false, problem: await upstreamProblem(response) };
  });
}
