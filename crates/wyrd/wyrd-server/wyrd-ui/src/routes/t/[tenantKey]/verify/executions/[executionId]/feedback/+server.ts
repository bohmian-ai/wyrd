import { json } from '@sveltejs/kit';
import { z } from 'zod';
import { reject } from '$lib/server/auth/session';
import { problem, relayAnswer } from '$lib/server/problem';
import type { RequestHandler } from './$types';

/** The save body the existing feedback operation takes; nothing else is forwarded. */
const Save = z
  .object({
    target: z.object({ step: z.string().min(1), item: z.number().int().nonnegative().optional(), finding: z.string().min(1).max(512) }).strict(),
    assessment: z.enum(['correct', 'incorrect', 'not_actionable']),
    note: z.string().max(2000).optional(),
    expected_revision: z.number().int().positive().optional()
  })
  .strict();

/**
 * Save the browser session's own assessment of one finding of this
 * execution's selected report through the existing feedback operation, and
 * relay its answer: the stored assessment, or the server's stable problem.
 * The server resolves the finding and checks the caller's current grants.
 */
export const PUT: RequestHandler = async ({ locals, params, request }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const body = Save.safeParse(await request.json().catch(() => null));
  if (!body.success) {
    const value = problem('validation');
    return json(value, { status: value.status, headers: { 'content-type': 'application/problem+json' } });
  }
  return relayAnswer(await session.api('PUT', `/verification/executions/${encodeURIComponent(params.executionId)}/feedback`, body.data), 'Feedback failed');
};
