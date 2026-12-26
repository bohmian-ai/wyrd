/**
 * The bindings a Card version declares, in declaration order. Everything
 * shown comes from the loaded version, so no row reads its Verifier. The open
 * binding is in the URL, and a link naming one this version does not declare
 * says so.
 */
import { useState, type ReactNode } from 'react';
import { Bell, ChevronDown, ChevronRight, Clock } from 'lucide-react';
import { CardLink } from '@spa/components/CardLink';
import { CELL, SearchInput, WIDE } from '@spa/components/library';
import { CodeBlock } from '@spa/components/ui/CodeBlock';
import { Badge, FOCUS, Notice, SelectMenu, TableHead, TableRow, cn } from '@spa/components/ui/core';
import type { Reaction } from '@spa/generated/contracts';
import { ACTIVATIONS, activationDetail, activationOf, reactionTarget, type DeclaredBinding } from './bindings';
import { NOTE, PAD } from './parts';
import { Template } from './PromptView';

/** Rows a list shows before it offers a filter. */
const FILTER_FROM = 8;

export function BindingTable({
  bindings,
  selected,
  onSelect,
  scopes = false,
}: {
  readonly bindings: readonly DeclaredBinding[];
  readonly selected?: string;
  readonly onSelect: (key: string | undefined) => void;
  /** Name what each binding judges, for a Service whose components have their own. */
  readonly scopes?: boolean;
}) {
  const [search, setSearch] = useState('');
  const [activation, setActivation] = useState('');
  const [scope, setScope] = useState('');
  const needle = search.trim().toLowerCase();
  const shown = bindings.filter(
    ({ key, alias, binding }) =>
      key.toLowerCase().includes(needle) &&
      (activation === '' || activationOf(binding.runs_on) === activation) &&
      (scope === '' || (alias ?? '.') === scope),
  );
  const aliases = [...new Set(bindings.map(({ alias }) => alias))];

  if (bindings.length === 0) return <p className={cn(NOTE, PAD, 'pb-4')}>This version declares no verification.</p>;
  return (
    <>
      {selected && !bindings.some(({ key }) => key === selected) && (
        <div className={cn(PAD, 'pb-3')}>
          <Notice tone="info" title="Binding not declared" detail={`This version declares no binding ${selected}.`} />
        </div>
      )}
      {(bindings.length > FILTER_FROM || scopes) && (
        <div className={cn(PAD, 'flex flex-wrap items-center gap-2.5 pb-3')}>
          <SearchInput
            label="Filter Verifiers"
            value={search}
            onChange={setSearch}
            className="min-w-[180px] flex-1"
          />
          {scopes && (
            <SelectMenu
              ariaLabel="Scope"
              value={scope}
              options={[
                { value: '', label: 'All bindings' },
                ...aliases.map((alias) => ({ value: alias ?? '.', label: alias ?? 'Service' })),
              ]}
              onChange={setScope}
              triggerClassName="px-2.5 text-[13px]"
            />
          )}
          <SelectMenu
            ariaLabel="Activation"
            value={activation}
            options={[
              { value: '', label: 'All activations' },
              ...Object.entries(ACTIVATIONS).map(([value, label]) => ({ value, label })),
            ]}
            onChange={setActivation}
            triggerClassName="px-2.5 text-[13px]"
          />
          <span role="status" className="text-[13px] text-[var(--muted)]">
            {shown.length === bindings.length ? `${bindings.length} bindings` : `${shown.length} of ${bindings.length}`}
          </span>
        </div>
      )}
      <table aria-label="Verification bindings" className="w-full table-fixed border-collapse text-left">
        <TableHead>
          <tr>
            <th scope="col" className={cn(CELL, 'first:pl-6')}>
              Verifier
            </th>
            <th scope="col" className={cn(CELL, 'w-[14%] max-[740px]:w-[24%]')}>
              Version
            </th>
            {scopes && (
              <th scope="col" className={cn(CELL, WIDE, 'w-[17%]')}>
                Judges
              </th>
            )}
            <th scope="col" className={cn(CELL, 'w-[22%] max-[740px]:w-[32%]')}>
              Activation
            </th>
            <th scope="col" className={cn(CELL, WIDE, 'w-[22%]')}>
              Reactions
            </th>
          </tr>
        </TableHead>
        <tbody>
          {shown.map((each) => (
            <BindingRows
              key={each.key}
              each={each}
              open={each.key === selected}
              scopes={scopes}
              onToggle={() => onSelect(each.key === selected ? undefined : each.key)}
            />
          ))}
        </tbody>
      </table>
      {shown.length === 0 && <p className={cn(NOTE, PAD, 'py-4')}>No matching bindings.</p>}
    </>
  );
}

function BindingRows({
  each: { key, alias, name, verifier, binding },
  open,
  scopes,
  onToggle,
}: {
  readonly each: DeclaredBinding;
  readonly open: boolean;
  readonly scopes: boolean;
  readonly onToggle: () => void;
}) {
  const Chevron = open ? ChevronDown : ChevronRight;
  const activation = activationOf(binding.runs_on);
  const reactions = (binding.on_failure?.length ?? 0) + (binding.on_verdict_change?.length ?? 0);
  return (
    <>
      <TableRow data-binding={key} selected={open} className="h-9 border-[var(--border-soft)]">
        <td className={cn(CELL, 'first:pl-6')}>
          <button
            type="button"
            aria-expanded={open}
            onClick={onToggle}
            className={cn(
              'flex w-full min-w-0 cursor-pointer items-center gap-2 rounded-sm border-0 bg-transparent p-0 text-left text-[13px] font-medium text-[var(--text)] hover:text-[var(--declare)]',
              open && 'text-[var(--declare)]',
              FOCUS,
              'focus-visible:-outline-offset-2',
            )}
          >
            <Chevron size={14} aria-hidden="true" className="shrink-0" />
            <span className="truncate" title={name}>
              {name}
            </span>
          </button>
        </td>
        <td className={cn(CELL, 'font-mono text-[12px]')}>{verifier ? `v${verifier.version}` : '—'}</td>
        {scopes && <td className={cn(CELL, WIDE, alias === null ? '' : 'font-mono text-[12px]')}>{alias ?? 'Service'}</td>}
        <td className={cn(CELL, activation === 'explicit' && 'text-[var(--muted)]')}>
          {activation === 'schedule' && <Clock size={13} aria-hidden="true" className="mr-1.5 inline align-[-2px]" />}
          {ACTIVATIONS[activation]}
        </td>
        <td className={cn(CELL, WIDE, 'text-[var(--muted)]')}>
          {reactions === 0 ? '—' : `${reactions} ${reactions === 1 ? 'reaction' : 'reactions'}`}
        </td>
      </TableRow>
      {open && (
        <tr className="border-b border-[var(--border)]">
          <td colSpan={scopes ? 5 : 4} className="p-0">
            <div
              role="region"
              aria-label={`Binding ${key}`}
              className="grid gap-x-7 gap-y-4 px-6 py-4 max-[740px]:px-3.5 min-[900px]:grid-cols-[minmax(200px,28%)_minmax(0,1fr)]"
            >
              <Part icon={<Clock size={14} aria-hidden="true" />} title="Activation">
                <p className="m-0 text-[13px] font-semibold">{ACTIVATIONS[activation]}</p>
                <p className="m-0 mt-0.5 font-mono text-[12px] text-[var(--muted)]">{activationDetail(binding.runs_on)}</p>
                {binding.runs_on?.description && <p className={cn(NOTE, 'mt-1')}>{binding.runs_on.description}</p>}
                {verifier && (
                  <p className="m-0 mt-2.5 text-[13px]">
                    <CardLink card={verifier}>Open {name}</CardLink>
                  </p>
                )}
              </Part>
              <div className="grid min-w-0 content-start gap-4 min-[900px]:border-l min-[900px]:border-[var(--border)] min-[900px]:pl-7">
                <Reactions title="On failure" reactions={binding.on_failure} />
                {Boolean(binding.on_verdict_change?.length) && (
                  <Reactions title="On verdict change" reactions={binding.on_verdict_change} />
                )}
              </div>
            </div>
          </td>
        </tr>
      )}
    </>
  );
}

function Part({ icon, title, children }: { readonly icon: ReactNode; readonly title: string; readonly children: ReactNode }) {
  return (
    <section className="min-w-0">
      <h3 className="m-0 mb-2 flex items-center gap-2 text-[13px] font-medium text-[var(--muted)]">
        {icon}
        {title}
      </h3>
      {children}
    </section>
  );
}

function Reactions({ title, reactions }: { readonly title: string; readonly reactions?: readonly Reaction[] }) {
  return (
    <Part icon={<Bell size={14} aria-hidden="true" />} title={title}>
      {!reactions?.length ? (
        <p className={NOTE}>None declared.</p>
      ) : (
        <ul className="m-0 grid list-none gap-3 p-0 min-[1100px]:grid-cols-2 min-[1100px]:gap-x-7">
          {reactions.map((reaction, index) => (
            <li key={index} className="min-w-0">
              <p className="m-0 flex min-w-0 items-center gap-2 text-[13px]">
                <span className="min-w-0 truncate font-semibold" title={reactionTarget(reaction)}>
                  {reactionTarget(reaction)}
                </span>
                {reaction.kind === 'destination' && (
                  <Badge tone={reaction.message ? 'declare' : 'neutral'}>{reaction.message ? 'Override' : 'Default'}</Badge>
                )}
              </p>
              {reaction.kind === 'destination' ? (
                <p className="m-0 mt-1.5 text-[13px] whitespace-pre-wrap [overflow-wrap:anywhere]">
                  {reaction.message ? (
                    <Template text={reaction.message} />
                  ) : (
                    <span className="text-[var(--muted)]">Sends the destination’s default message.</span>
                  )}
                </p>
              ) : (
                <div className="mt-1.5">
                  {reaction.description && <p className={cn(NOTE, 'mb-1.5')}>{reaction.description}</p>}
                  {reaction.body !== undefined && reaction.body !== null && (
                    <CodeBlock code={JSON.stringify(reaction.body, null, 2)} language="json" maxHeight="max-h-[180px]" />
                  )}
                </div>
              )}
            </li>
          ))}
        </ul>
      )}
    </Part>
  );
}
