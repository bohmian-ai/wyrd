// What the reviewer saves on the Gateway Controls and Pricing tabs. It lives only in this browser tab: nothing is
// sent anywhere and nothing is enforced. Kept in a module so switching tabs keeps it.
import { OVERRIDES } from './gateway-data.js';

let next = 100;
export const newId = () => `r${++next}`;

/** The tenant's governance, fallback and capture policy, one section per Controls card. */
export const policy = $state({
  limits: [
    { id: 'r1', subject: 'tenant', target: 'all', rpm: '1200', tpm: '2000000', concurrent: '64' },
    { id: 'r2', subject: 'principal:support-bot', target: 'deployment:support-chat', rpm: '300', tpm: '', concurrent: '16' },
  ],
  budgets: [
    { id: 'r3', subject: 'tenant', period: 'day', amount: '40' },
    { id: 'r4', subject: 'tenant', period: 'month', amount: '900' },
    { id: 'r5', subject: 'role:Analysts', period: 'month', amount: '300' },
  ],
  unknown: { cost: 'allow_unpriced' },
  fallback: [
    { id: 'r6', scope: 'model:summaries/claude-sonnet-4-5', candidates: ['support-chat/gpt-4.1'] },
    { id: 'r7', scope: 'operation:embeddings', candidates: ['embeddings/gemini-embedding-001'] },
  ],
  capture: { mode: 'payload', request: true, response: true },
});

/** Section → when it was last saved in this preview. */
export const savedAt = $state({});
/** Model → tenant price override, and model → when it last changed in this preview. */
export const overrides = $state(structuredClone(OVERRIDES));
export const overrideChanged = $state({});
