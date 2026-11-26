import {
  CardRefSchema,
  loadPanel,
  wyrdProblem,
  type ArtifactTableProps,
  type CardFactsProps,
  type CardHeaderProps,
  type ComponentName,
  type Problem,
  type PromptMessagesProps,
  type PromptVariablesProps,
  type RelationshipListProps,
  type RunsOnProps,
  type UsedByProps,
  type VerifierDefinitionProps,
  type VersionDiffProps
} from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { reject } from '$lib/server/auth/session';
import { CARD_TABS, PROMPT_TABS, SERVICE_TABS, SUBJECT_TABS, VERIFIER_TABS } from '$lib/cards-host';
import { loadServiceSections, serviceSelection } from '$lib/service-host';
import { loadSubjectSections } from '$lib/subject-host';
import type { PageServerLoad } from './$types';

/**
 * One exact Card version as this tenant's browser session. The URL must name
 * the exact kind, name and version; a missing or invalid one is a validation
 * problem with no read, never a latest-version lookup. The header's Card
 * read gates every other panel, so a denied or missing Card issues no
 * dependent read; only the selected tab's panels load. An Agent's overview
 * also reads each exact Prompt it references.
 */
export const load: PageServerLoad = async ({ locals, url, request }) => {
  const query = Object.fromEntries(['kind', 'name', 'version', 'uid'].flatMap((key) => (url.searchParams.has(key) ? [[key, url.searchParams.get(key)]] : [])));
  const parsed = CardRefSchema.safeParse(query);
  if (!parsed.success) {
    const [issue] = parsed.error.issues;
    return { problem: wyrdProblem('validation', `The Card URL ${issue.path.join('.') || 'reference'}: ${issue.message}`) };
  }
  const cardRef = parsed.data;
  const kind = cardRef.kind;
  const tabs =
    kind === 'Prompt' ? PROMPT_TABS : kind === 'Verifier' ? VERIFIER_TABS : kind === 'Service' ? SERVICE_TABS : kind === 'Model' || kind === 'Data' ? SUBJECT_TABS : CARD_TABS;
  const tab = tabs.find((each) => each.id === url.searchParams.get('tab'))?.id ?? 'overview';
  const compare = url.searchParams.get('compare') ?? undefined;
  const session = locals.browserSession ?? reject('unauthenticated');
  // Reads the SDK has no method for, such as a Card by UID, go through this session's own `/v1` GET.
  const context = { executor: nodeExecutor(session.client(), (path) => session.api('GET', path)), signal: request.signal };
  const panel = (component: ComponentName, input: object) => loadPanel(component, input, context);

  const header = (await panel('CardHeader', { cardRef, tabs, tab })) as CardHeaderProps;
  if (header.result.state !== 'populated') return { cardRef, tab, compare, header };
  const one = { cardRef };
  if (tab === 'files') return { cardRef, tab, compare, header, files: (await panel('ArtifactTable', one)) as ArtifactTableProps };
  if (tab === 'yaml') return { cardRef, tab, compare, header, yaml: (await panel('CardFacts', { cardRef, yaml: true })) as CardFactsProps };
  // Only a Prompt compares versions field by field; every other kind's Versions tab lists the header's versions.
  if (tab === 'versions' && cardRef.kind !== 'Prompt') return { cardRef, tab, compare, header };
  if (tab === 'versions')
    return { cardRef, tab, compare, header, diff: (await panel('VersionDiff', compare ? { cardRef, otherVersion: compare } : one)) as VersionDiffProps | Problem };
  const [facts, relationships] = (await Promise.all([panel('CardFacts', one), panel('RelationshipList', one)])) as [CardFactsProps, RelationshipListProps];
  if (cardRef.kind === 'Verifier') {
    const [definition, runsOn] = (await Promise.all([panel('VerifierDefinition', one), panel('RunsOn', one)])) as [VerifierDefinitionProps, RunsOnProps];
    return { cardRef, tab, compare, header, facts, relationships, verifier: { definition, runsOn } };
  }
  if (cardRef.kind === 'Agent') {
    // An Agent's behaviour is its Prompts, so each exact Prompt it references is shown with it.
    const refs = relationships.result.state === 'populated' ? relationships.result.data.outbound.filter((each) => each.ref.kind === 'Prompt') : [];
    const prompts = (await Promise.all(refs.map((each) => panel('PromptMessages', { cardRef: each.ref })))) as PromptMessagesProps[];
    return { cardRef, tab, compare, header, facts, relationships, prompts };
  }
  const selection = serviceSelection(header.result.data.card, cardRef.version);
  if (selection)
    return { cardRef, tab, compare, header, facts, relationships, service: { selection, sections: await loadServiceSections(context, header.result.data.card, selection) } };
  if (cardRef.kind === 'Model' || cardRef.kind === 'Data') {
    const [subject, artifacts] = await Promise.all([loadSubjectSections(context, header.result.data.card), panel('ArtifactTable', one) as Promise<ArtifactTableProps>]);
    return { cardRef, tab, compare, header, facts, relationships, subject, artifacts };
  }
  if (cardRef.kind !== 'Prompt') return { cardRef, tab, compare, header, facts, relationships };
  const [messages, variables, usedBy, diff] = (await Promise.all([
    panel('PromptMessages', one),
    panel('PromptVariables', one),
    panel('UsedBy', one),
    panel('VersionDiff', one)
  ])) as [PromptMessagesProps, PromptVariablesProps, UsedByProps, VersionDiffProps];
  return { cardRef, tab, compare, header, facts, relationships, prompt: { messages, variables, usedBy, diff } };
};
