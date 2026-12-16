/**
 * One exact Card version: name, kind, lifecycle status, copyable identity,
 * host tabs and Open in Observe. The version chooser reads nothing until the
 * reader opens it; then it shows one page of the family's versions, highest
 * SemVer precedence first, with its own state, so a failed page never hides
 * the Card itself. The shown version stays shown whatever page is open.
 */
import type { ReactNode } from 'react';
import type { ActionProps, CardRef, IntentLink } from 'wyrd-ai-ui/contract';
import { fmtAgo, fmtCardRef, fmtInstant, fmtShortId, parseInstant } from 'wyrd-ai-ui/format';
import type { CardHeaderProps } from 'wyrd-ai-ui/loaders';
import { ActionNotice, BODY, CONTROL, IntentNav, LINK, MONO, ProblemNotice } from '~/components/repositories/parts';
import { Button, EmptyState, PageHeader, Section, Tabs, cn } from '~/components/ui/primitives';
import { CopyButton } from '~/components/verify/parts';
import { Copy, StatusBadge } from './CardPanels';

/**
 * `primary` replaces the header's primary action. A Prompt or Data Card runs
 * no workload, so it never offers Open in Observe; its host may offer another
 * action here, such as opening an Agent that uses it. `link` is the URL a
 * routing host gives an intent: each navigation is then a real link. Without
 * one, it is a button.
 */
export function CardHeader({ input, result, actions = {}, onaction, primary, link }: CardHeaderProps & ActionProps & { primary?: ReactNode; link?: IntentLink }) {
  if (result.state === 'loading') return <EmptyState title={`Loading ${input.cardRef.name}@${input.cardRef.version}`} />;
  if (result.state === 'denied' || result.state === 'error') {
    return (
      <div className={BODY}>
        <ProblemNotice problem={result.problem} />
      </div>
    );
  }
  if (result.state !== 'populated') return null;

  const { card, versions, registered } = result.data;
  /** The description the Card's spec declares, when it declares one; a Verifier's definition panel shows its own. */
  const declared = card.kind === 'Verifier' ? undefined : (card.spec as { description?: unknown } | undefined)?.description;
  const description = typeof declared === 'string' && declared.trim() ? declared : undefined;
  const ref: CardRef = { kind: card.kind, name: card.metadata.name, version: input.cardRef.version };
  const phase = card.status?.phase;
  const tab = input.tab ?? input.tabs?.[0]?.id;
  const nav = { link, onaction };
  const observe = actions['card.open_in_observe'];
  /** The one refused navigation to say; a pending one says nothing. */
  const refused = [actions['card.version'], actions['card.versions'], actions['card.tab'], observe].find((state) => state && state.state !== 'pending' && state.state !== 'success');

  return (
    <>
      <PageHeader
        className="border-b-0 pb-4"
        eyebrow={card.kind}
        title={
          <span className="flex flex-wrap items-center gap-2.5">
            <span>{card.metadata.name}</span>
            <IntentNav
              {...nav}
              className={cn(CONTROL, 'font-mono')}
              title={versions ? `Close the versions of ${ref.name}` : `Choose another version of ${ref.name}`}
              intent={versions ? { name: 'card.tab', input: { tab } } : { name: 'card.versions', input: {} }}
            >
              v{ref.version} {versions ? '▴' : '▾'}
            </IntentNav>
            {phase && <StatusBadge status={phase} />}
          </span>
        }
        description={
          <>
            {description && <span className="mb-1.5 block max-w-[80ch] text-[var(--text)]">{description}</span>}
            <span className="flex flex-wrap items-center gap-x-4 gap-y-1 text-[12px]">
              <span className="font-mono">
                {ref.kind} / {ref.name}@{ref.version}
              </span>
              {card.metadata.uid && (
                <span title={card.metadata.uid}>
                  uid <span className="font-mono">{fmtShortId(card.metadata.uid)}</span> <Copy text={card.metadata.uid} label="Copy uid" />
                </span>
              )}
              {registered && (
                <span>
                  registered{' '}
                  {/* Age is against the clock of each render; the browser keeps the server's until it renders again. */}
                  <time dateTime={registered} title={fmtInstant(parseInstant(registered))} suppressHydrationWarning>
                    {fmtAgo(parseInstant(registered))}
                  </time>
                </span>
              )}
            </span>
          </>
        }
        actions={
          <>
            <CopyButton className={CONTROL} label="Copy ref" text={fmtCardRef(ref)} />
            {primary ??
              (ref.kind !== 'Prompt' && ref.kind !== 'Data' && (
                <Button
                  variant="primary"
                  disabled={!onaction || observe?.state === 'pending' || observe?.state === 'unavailable'}
                  aria-busy={observe?.state === 'pending' ? 'true' : undefined}
                  onClick={() => onaction?.({ name: 'card.open_in_observe', input: { card_ref: ref } })}
                >
                  Open in Observe ↗
                </Button>
              ))}
          </>
        }
      />
      {(versions || refused) && (
        <div className="flex flex-col gap-3 px-6 pb-4">
          <ActionNotice state={refused} />
          {versions && (
            <Section title={`Versions of ${ref.name}`}>
              {versions.state === 'populated' ? (
                <nav aria-label={`Versions of ${ref.name}`} className="flex flex-wrap items-center gap-x-4 gap-y-2">
                  {!versions.data.items.some((item) => item.version === ref.version) && (
                    <span aria-current="page" className={cn(MONO, 'font-semibold text-[var(--text)]')}>
                      v{ref.version} · shown
                    </span>
                  )}
                  {versions.data.items.map((item) => (
                    <span key={item.card_uid} className="inline-flex items-baseline gap-1.5">
                      <IntentNav
                        {...nav}
                        intent={{ name: 'card.version', input: { card_ref: { ...ref, version: item.version } } }}
                        current={item.version === ref.version}
                        className={cn(LINK, MONO, 'aria-[current=true]:font-semibold aria-[current=true]:text-[var(--text)]')}
                      >
                        v{item.version}
                      </IntentNav>
                      <span className="text-[12px] text-[var(--muted)]">{item.status}</span>
                    </span>
                  ))}
                  {versions.data.next && (
                    <IntentNav {...nav} intent={{ name: 'card.versions', input: { cursor: versions.data.next } }}>
                      More versions
                    </IntentNav>
                  )}
                </nav>
              ) : versions.state === 'denied' || versions.state === 'error' ? (
                <ProblemNotice problem={versions.problem} />
              ) : null}
            </Section>
          )}
        </div>
      )}
      {input.tabs?.length ? (
        <Tabs
          aria-label={`${card.metadata.name} sections`}
          className="px-6"
          tabs={input.tabs.map((each) => ({ id: each.id, label: each.label, disabled: !onaction }))}
          value={tab ?? input.tabs[0].id}
          onChange={(next) => onaction?.({ name: 'card.tab', input: { tab: next } })}
        />
      ) : (
        <div className="border-b border-[var(--border)]" />
      )}
    </>
  );
}
