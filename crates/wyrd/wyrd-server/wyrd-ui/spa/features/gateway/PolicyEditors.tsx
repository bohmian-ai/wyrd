/**
 * The dialogs that edit one budget or one limit. Applying changes only the
 * section's draft; nothing is stored until that section is saved.
 */
import { useId, useState, type FormEvent, type ReactNode } from 'react';
import { useInfiniteQuery, type UseInfiniteQueryResult, type UseQueryResult } from '@tanstack/react-query';
import { Building2, Server, ShieldCheck, User, Wallet } from 'lucide-react';
import { NextPageButton, Segmented } from '@spa/components/library';
import { Button, Field, Input, Modal, ProblemNotice, SelectMenu, cn } from '@spa/components/ui/core';
import type {
  AccountingPeriod,
  BudgetExhaustionAction,
  GatewayBudget,
  GatewayDeploymentModels,
  GatewayLimit,
  PrincipalChoice,
} from '@spa/generated/contracts';
import { fmtExact } from '@spa/lib/format';
import { shownProblem } from '@spa/lib/problems';
import { roleChoicesQueryOptions } from '@spa/lib/queries';
import {
  budgetKey,
  coverage,
  coverageDraft,
  isBudgetAmount,
  limitKey,
  modelAddress,
  periodReset,
  resolveSubject,
  targetLabel,
  type CoverageDraft,
  type SubjectKind,
} from './policy';
import { utcDay } from './shared';

type Paged = Pick<
  UseInfiniteQueryResult<unknown, Error>,
  'error' | 'hasNextPage' | 'isFetchingNextPage' | 'isFetchNextPageError' | 'fetchNextPage'
>;

/** What an editor can offer to choose from. */
export interface PolicyChoices {
  readonly tenant: string;
  readonly viewer: string;
  readonly principals: readonly PrincipalChoice[];
  readonly principalPages: Paged & Pick<UseInfiniteQueryResult, 'isPending'>;
  /** The read naming stored principals the first page did not. */
  readonly names: Pick<UseQueryResult<unknown, Error>, 'error' | 'isFetching'>;
  readonly deployments: readonly GatewayDeploymentModels[];
  readonly deploymentPages: Paged;
}

const SUBJECTS = [
  { value: 'workspace', label: 'Workspace', icon: Building2 },
  { value: 'role', label: 'Role', icon: ShieldCheck },
  { value: 'service', label: 'Service account', icon: Server },
  { value: 'user', label: 'User', icon: User },
] as const;
const TARGETS = [
  { value: 'all', label: 'All deployments' },
  { value: 'deployment', label: 'Deployment' },
  { value: 'model', label: 'Model' },
] as const;
const WIDE_CONTROL = 'w-full justify-between font-normal';

/** Every address the loaded deployments list, offered while one is typed. */
export function ModelAddresses({ id, deployments }: { readonly id: string; readonly deployments: readonly GatewayDeploymentModels[] }) {
  return (
    <datalist id={id}>
      {deployments.flatMap(({ name, models }) =>
        (models ?? []).map((model) => <option key={`${name}/${model}`} value={modelAddress({ deployment: name, model })} />),
      )}
    </datalist>
  );
}

/** Who a rule applies to and which calls it covers. */
function CoverageFields({
  draft,
  onDraft,
  roles,
  choices,
  noun,
  attempted,
}: {
  readonly draft: CoverageDraft;
  readonly onDraft: (draft: CoverageDraft) => void;
  /** Whether a role can be chosen; limits have no role subject. */
  readonly roles: boolean;
  readonly choices: PolicyChoices;
  readonly noun: string;
  /** Applying was tried, so say what is missing. */
  readonly attempted: boolean;
}) {
  const ids = { subject: useId(), deployment: useId(), models: useId() };
  // Read only once a role is wanted.
  const roleQuery = useInfiniteQuery({
    ...roleChoicesQueryOptions(choices.tenant, choices.viewer),
    enabled: draft.who === 'role',
  });
  const identityError = choices.principalPages.error ?? choices.names.error;
  const { subject, target } = coverage(draft);
  const named = SUBJECTS.find(({ value }) => value === draft.who)?.label ?? '';
  const missing = attempted && subject === null ? `Choose a ${named.toLowerCase()}.` : undefined;
  const roleNames = roleQuery.data?.pages.flatMap((page) => page.roles.map(({ name }) => name)) ?? [];
  const people = choices.principals.filter(({ kind }) => (kind === 'service') === (draft.who === 'service'));
  return (
    <>
      <Choice label={`${noun} applies to`}>
        <Segmented
          label={`${noun} applies to`}
          options={roles ? SUBJECTS : SUBJECTS.filter(({ value }) => value !== 'role')}
          value={draft.who}
          onChange={(who: SubjectKind) => onDraft({ ...draft, who, principal: '' })}
          className="w-full"
        />
      </Choice>
      {draft.who === 'unresolved' && (
        <div className="grid gap-1.5 text-[13px]">
          <p role="status" className="m-0 text-[var(--muted)]">
            {choices.principalPages.isPending || choices.names.isFetching
              ? 'Identifying the current principal…'
              : 'The current principal could not be identified. It is kept unless you choose another.'}
          </p>
          <code className="break-all text-[12px]">{draft.principal}</code>
          {identityError && <ProblemNotice problem={shownProblem(identityError)} />}
        </div>
      )}
      {draft.who === 'role' && (
        <Field id={ids.subject} label="Role" error={missing}>
          <SelectMenu
            id={ids.subject}
            ariaLabel="Role"
            value={draft.role}
            placeholder={roleQuery.isPending ? 'Loading roles…' : 'Choose a role'}
            options={[...new Set([...(draft.role ? [draft.role] : []), ...roleNames])].map((name) => ({ value: name, label: name }))}
            onChange={(role) => onDraft({ ...draft, role })}
            triggerClassName={WIDE_CONTROL}
          />
          {roleQuery.error && <ProblemNotice problem={shownProblem(roleQuery.error)} />}
          <NextPageButton query={roleQuery}>More roles</NextPageButton>
        </Field>
      )}
      {(draft.who === 'service' || draft.who === 'user') && (
        <Field id={ids.subject} label={named} error={missing}>
          <SelectMenu
            id={ids.subject}
            ariaLabel={named}
            value={draft.principal}
            placeholder={`Choose a ${named.toLowerCase()}`}
            options={people.map(({ principal_id, label }) => ({ value: principal_id, label }))}
            onChange={(principal) => onDraft({ ...draft, principal })}
            triggerClassName={WIDE_CONTROL}
          />
          {choices.principalPages.error && <ProblemNotice problem={shownProblem(choices.principalPages.error)} />}
          <NextPageButton query={choices.principalPages}>More people and service accounts</NextPageButton>
        </Field>
      )}
      <Choice label="Target">
        <Segmented label="Target" options={TARGETS} value={draft.what} onChange={(what) => onDraft({ ...draft, what })} className="w-full" />
      </Choice>
      {draft.what === 'deployment' && (
        <Field id={ids.deployment} label="Deployment" error={attempted && target === null ? 'Choose a deployment.' : undefined}>
          <SelectMenu
            id={ids.deployment}
            ariaLabel="Deployment"
            value={draft.deployment}
            placeholder="Choose a deployment"
            options={[...new Set([...(draft.deployment ? [draft.deployment] : []), ...choices.deployments.map(({ name }) => name)])].map((name) => ({
              value: name,
              label: name,
            }))}
            onChange={(deployment) => onDraft({ ...draft, deployment })}
            triggerClassName={WIDE_CONTROL}
          />
          <NextPageButton query={choices.deploymentPages}>More deployments</NextPageButton>
        </Field>
      )}
      {draft.what === 'model' && (
        <Field label="Model address" error={attempted && target === null ? 'Name the model as deployment/model.' : undefined}>
          <Input list={ids.models} value={draft.model} placeholder="deployment/model" onChange={(event) => onDraft({ ...draft, model: event.target.value })} />
          <ModelAddresses id={ids.models} deployments={choices.deployments} />
          <NextPageButton query={choices.deploymentPages}>More deployments</NextPageButton>
        </Field>
      )}
    </>
  );
}

/** A labelled group of buttons, which has no single control a `<label>` could name. */
function Choice({ label, children }: { readonly label: string; readonly children: ReactNode }) {
  return (
    <div className="grid gap-1.5">
      <span className="text-[13px] font-medium">{label}</span>
      {children}
    </div>
  );
}

interface EditorProps<T> {
  /** The rule being edited; null adds one. */
  readonly rule: T | null;
  /** The draft's other rules, which this one may not repeat. */
  readonly others: readonly T[];
  readonly choices: PolicyChoices;
  readonly onApply: (rule: T) => void;
  readonly onRemove: () => void;
  readonly onClose: () => void;
}

function EditorDialog<T>({
  noun,
  form,
  editor,
  children,
  onSubmit,
}: {
  readonly noun: 'budget' | 'limit';
  readonly form: string;
  readonly editor: EditorProps<T>;
  readonly children: ReactNode;
  readonly onSubmit: () => void;
}) {
  function submit(event: FormEvent) {
    event.preventDefault();
    onSubmit();
  }
  return (
    <Modal
      open
      onOpenChange={(open) => {
        if (!open) editor.onClose();
      }}
      title={`${editor.rule ? 'Edit' : 'Add'} ${noun}`}
      className="w-[640px]"
      footer={
        <>
          {editor.rule && (
            <Button type="button" variant="danger" className="mr-auto" onClick={editor.onRemove}>
              Remove {noun}
            </Button>
          )}
          <Button type="button" onClick={editor.onClose}>
            Cancel
          </Button>
          <Button type="submit" form={form} variant="primary">
            Apply to draft
          </Button>
        </>
      }
    >
      <form id={form} noValidate onSubmit={submit} className="grid gap-4 px-2">
        {children}
      </form>
    </Modal>
  );
}

const PERIODS = [
  { value: 'calendar_month_utc', label: 'UTC month' },
  { value: 'calendar_day_utc', label: 'UTC day' },
] as const;
const EXHAUSTION = [
  { value: 'allow_and_report', label: 'Report only', effect: 'Keep allowing calls.' },
  { value: 'reject', label: 'Reject', effect: 'Block covered attempts.' },
] as const;

export function BudgetEditor({ currency, ...editor }: EditorProps<GatewayBudget> & { readonly currency: string }) {
  const { rule, others, choices, onApply } = editor;
  const form = useId();
  const period = useId();
  const [edited, setDraft] = useState(() => coverageDraft(rule));
  const [amount, setAmount] = useState(rule?.amount ?? '');
  const [resets, setResets] = useState<AccountingPeriod>(rule?.period ?? 'calendar_month_utc');
  const [exhausted, setExhausted] = useState<BudgetExhaustionAction>(rule?.on_exhaustion ?? 'allow_and_report');
  const [attempted, setAttempted] = useState(false);

  const draft = resolveSubject(edited, choices.principals);
  const { subject, target } = coverage(draft);
  const money = rule?.currency ?? currency;
  const valid = isBudgetAmount(amount.trim());
  const next: GatewayBudget | null =
    subject && target && valid
      ? { subject, target, period: resets, amount: amount.trim(), currency: money, on_exhaustion: exhausted }
      : null;
  const duplicate = subject !== null && target !== null && others.some((other) => budgetKey(other) === budgetKey({ subject, target, period: resets }));
  const who =
    draft.who === 'workspace'
      ? 'Whole workspace'
      : draft.who === 'role'
        ? `Role · ${draft.role}`
        : (choices.principals.find(({ principal_id }) => principal_id === draft.principal)?.label ?? draft.principal);

  function apply() {
    setAttempted(true);
    if (next && !duplicate) onApply(next);
  }

  return (
    <EditorDialog noun="budget" form={form} editor={editor} onSubmit={apply}>
      <CoverageFields draft={draft} onDraft={setDraft} roles choices={choices} noun="Budget" attempted={attempted} />
      <div className="grid grid-cols-2 items-start gap-3.5 max-[580px]:grid-cols-1">
        <Field
          label={`Amount · ${money}`}
          error={attempted && !valid ? 'Enter an amount above zero, such as 500 or 0.25.' : undefined}
        >
          <Input inputMode="decimal" value={amount} onChange={(event) => setAmount(event.target.value)} />
        </Field>
        <Field id={period} label="Reset period">
          <SelectMenu id={period} ariaLabel="Reset period" options={PERIODS} value={resets} onChange={setResets} triggerClassName={WIDE_CONTROL} />
        </Field>
      </div>
      <fieldset className="m-0 grid grid-cols-2 gap-x-3.5 gap-y-1.5 border-0 p-0 max-[580px]:grid-cols-1">
        <legend className="mb-1.5 p-0 text-[13px] font-medium">When the budget is exhausted</legend>
        {EXHAUSTION.map(({ value, label, effect }) => (
          <label
            key={value}
            className={cn(
              'flex cursor-pointer gap-2.5 rounded-md border border-[var(--border)] px-3 py-2.5 text-[14px]',
              value === exhausted && 'border-[var(--declare)] bg-[var(--declare-soft)]',
            )}
          >
            <input
              type="radio"
              name={`${form}-exhausted`}
              checked={value === exhausted}
              onChange={() => setExhausted(value)}
              className="mt-1 accent-[var(--declare)]"
            />
            <span>
              <span className="font-medium">{label}</span>
              <small className="block text-[13px] text-[var(--muted)]">{effect}</small>
            </span>
          </label>
        ))}
      </fieldset>
      {next && (
        <div className="flex items-center gap-3 rounded-md bg-[var(--surface-2)] px-5 py-3">
          <Wallet size={17} aria-hidden="true" className="shrink-0 text-[var(--declare)]" />
          <p className="m-0 text-[13px]">
            <b className="font-semibold">
              {who} · {fmtExact(next.amount, money)} / {resets === 'calendar_day_utc' ? 'day' : 'month'}
            </b>
            <span className="block text-[12px] text-[var(--muted)]">
              {targetLabel(next.target)} · Resets {utcDay(periodReset(resets))}, 00:00 UTC
            </span>
          </p>
        </div>
      )}
      <p className="m-0 text-[13px] text-[var(--muted)]">
        {exhausted === 'reject'
          ? 'Unpriced attempts, and calls without an output token limit, are blocked even before this budget runs out. Other eligible fallbacks can still run.'
          : 'Calls continue after this budget runs out. Unpriced attempts are not counted.'}{' '}
        A budget never gives anyone access to a model.
      </p>
      {duplicate && (
        <p role="alert" className="m-0 text-[13px] text-[var(--danger-text)]">
          A budget already covers this identity, target and period. Edit the existing budget or change the scope.
        </p>
      )}
    </EditorDialog>
  );
}

const MEASURES = [
  { field: 'requests_per_minute', label: 'Requests / min' },
  { field: 'tokens_per_minute', label: 'Tokens / min' },
  { field: 'concurrent_calls', label: 'Concurrent calls' },
] as const;

export function LimitEditor(editor: EditorProps<GatewayLimit>) {
  const { rule, others, choices, onApply } = editor;
  const form = useId();
  const [edited, setDraft] = useState(() => coverageDraft(rule));
  const [values, setValues] = useState(() => MEASURES.map(({ field }) => String(rule?.[field] ?? '')));
  const [attempted, setAttempted] = useState(false);

  const draft = resolveSubject(edited, choices.principals);
  const { subject: chosen, target } = coverage(draft);
  // A limit has no role subject, and its editor offers none.
  const subject = chosen !== null && chosen !== 'tenant' && 'role' in chosen ? null : chosen;
  const whole = (text: string) => text.trim() === '' || (/^\d+$/.test(text.trim()) && Number(text) > 0 && Number.isSafeInteger(Number(text)));
  const empty = values.every((text) => text.trim() === '');
  const duplicate =
    subject !== null && target !== null && others.some((other) => limitKey(other) === limitKey({ subject, target }));

  function apply() {
    setAttempted(true);
    if (!subject || !target || duplicate || empty || !values.every(whole)) return;
    const [requests, tokens, concurrent] = values.map((text) => (text.trim() === '' ? null : Number(text)));
    onApply({
      subject,
      target,
      requests_per_minute: requests,
      tokens_per_minute: tokens,
      concurrent_calls: concurrent,
    });
  }

  return (
    <EditorDialog noun="limit" form={form} editor={editor} onSubmit={apply}>
      <CoverageFields draft={draft} onDraft={setDraft} roles={false} choices={choices} noun="Limit" attempted={attempted} />
      <div className="grid grid-cols-3 items-start gap-3.5 max-[580px]:grid-cols-1">
        {MEASURES.map(({ field, label }, index) => (
          <Field key={field} label={label} error={attempted && !whole(values[index]) ? 'Enter a whole number above zero.' : undefined}>
            <Input
              inputMode="numeric"
              value={values[index]}
              onChange={(event) => setValues(values.with(index, event.target.value))}
            />
          </Field>
        ))}
      </div>
      <p className="m-0 text-[13px] text-[var(--muted)]">A blank value adds no limit of that kind.</p>
      {(duplicate || (attempted && empty)) && (
        <p role="alert" className="m-0 text-[13px] text-[var(--danger-text)]">
          {duplicate
            ? 'A limit already covers this caller and target. Edit the existing limit or change the scope.'
            : 'Set at least one limit.'}
        </p>
      )}
    </EditorDialog>
  );
}
