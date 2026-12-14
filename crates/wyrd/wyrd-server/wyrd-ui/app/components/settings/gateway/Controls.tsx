import { Fragment, useEffect, useRef, useState, type FormEvent } from 'react';
import { Link, useFetcher } from 'react-router';
import { SECTIONS, fmtClock, fmtInt, fmtMoney, fmtWhen, modelPaths, type Draft, type Section } from '$lib/gateway';
import { guidance } from '~/components/observe/Console';
import { DataTable, LINK, NUM, TD } from '~/components/repositories/parts';
import { FIELD_ERROR, FOOT, HINT } from '~/components/settings/parts';
import { Refusal } from '~/components/settings/Refusal';
import { useRolePages } from '~/components/settings/RolePicker';
import { Button, Checkbox, Field, Input, Notice, Section as Panel, Select, cn } from '~/components/ui/primitives';
import type { GatewayActed, GatewayData } from '~/routes/tenant-settings-gateway';
import { More } from './More';

type Data = Extract<GatewayData, { tab: 'controls' }>;
type Errors = Record<string, string>;
/** The draft's row lists, each row carrying its own id. */
type Rows = 'limits' | 'budgets' | 'fallback';

const OPERATIONS = [
  ['chat_completions', 'Chat Completions'],
  ['responses', 'Responses'],
  ['embeddings', 'Embeddings'],
  ['batches', 'Batches'],
] as const;
const LIMIT_FIELDS = [
  ['rpm', 'Requests per minute'],
  ['tpm', 'Tokens per minute'],
  ['concurrent', 'Concurrent calls'],
] as const;
const MUTED = 'text-[var(--muted)]';
const SMALL_MUTED = 'text-[12.5px] text-[var(--muted)]';
const BAD = 'text-[var(--danger-text)]';
/** A numeric input in a table cell. */
const SHORT = 'w-28 font-mono';
const FIELDSET = 'm-0 grid min-w-0 gap-2 border-0 p-0';
const LEGEND = 'p-0 text-[12.5px] font-medium text-[var(--text)]';
/** A radio and its label, matching the `Checkbox` primitive. */
const CHOICE = 'inline-flex items-center gap-2 text-[13px] text-[var(--text)]';
const RADIO = 'h-3.5 w-3.5 cursor-pointer accent-[var(--declare)] focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--declare)]';
const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);
const posInt = (v: string) => /^[1-9]\d*$/.test(v.trim());
const amount = (v: string) => /^\d+(\.\d{1,2})?$/.test(v.trim()) && Number(v) > 0;
/** Stored choices the lists no longer offer stay selectable, so a save never silently changes them. */
const extra = (values: string[], offered: string[]) => [...new Set(values.filter((v) => !offered.includes(v)))];
const scopeLabel = (s: string) => (s === 'global' ? 'All calls' : s.startsWith('operation:') ? (OPERATIONS.find(([k]) => `operation:${k}` === s)?.[1] ?? s.slice(10)) : s.slice(6));

/** Each card's checks, following the gateway contracts; the server checks every save again. */
const CHECK: Record<Section, (d: Draft, currency: string) => Errors> = {
  limits(d) {
    const e: Errors = {};
    const seen = new Set<string>();
    for (const r of d.limits) {
      for (const [f] of LIMIT_FIELDS) if (r[f].trim() && !posInt(r[f])) e[`${r.id}.${f}`] = 'A whole number of 1 or more, or blank';
      if (![r.rpm, r.tpm, r.concurrent].some((v) => v.trim())) e[`${r.id}.rpm`] = 'Set at least one limit, or remove the row';
      const key = `${r.subject}|${r.target}`;
      if (seen.has(key)) e[`${r.id}.subject`] = 'Another limit already covers this caller and target';
      seen.add(key);
    }
    return e;
  },
  budgets(d, currency) {
    const e: Errors = {};
    const seen = new Set<string>();
    for (const r of d.budgets) {
      if (!amount(r.amount)) e[`${r.id}.amount`] = `A positive amount in ${currency}, up to two decimals`;
      const key = `${r.subject}|${r.period}`;
      if (seen.has(key)) e[`${r.id}.subject`] = 'Another budget already covers this subject and period';
      seen.add(key);
    }
    return e;
  },
  fallback(d) {
    const e: Errors = {};
    const seen = new Set<string>();
    for (const r of d.fallback) {
      if (!r.candidates.length) e[`${r.id}.candidates`] = 'Add at least one candidate, or remove the rule';
      else if (new Set(r.candidates).size !== r.candidates.length) e[`${r.id}.candidates`] = 'A candidate is listed twice';
      else if (r.scope.startsWith('model:') && r.candidates.includes(r.scope.slice(6))) e[`${r.id}.candidates`] = 'A model cannot fall back to itself';
      if (seen.has(r.scope)) e[`${r.id}.scope`] = 'Another rule already has this scope';
      seen.add(r.scope);
    }
    return e;
  },
  capture(d): Errors {
    return d.capture.mode === 'payload' && !d.capture.request && !d.capture.response ? { 'capture.fields': 'Choose the request, the response or both' } : {};
  },
};

/**
 * Gateway → Controls: the workspace's limits, budgets, unknown-cost
 * admission, fallback rules and capture, each card edited and saved on its
 * own. Validation follows the gateway contracts (a limit sets at least one
 * value, amounts are positive, one rule per scope, no repeated or
 * self-referencing fallback, payload capture names a field); the server
 * checks every save again and its refusal is shown on the card, with nothing
 * changed.
 */
export function Controls({ data, to }: { data: Data; to: (path: string, params?: Record<string, string>) => string }) {
  const fetcher = useFetcher<GatewayActed>();
  const form = fetcher.data;
  /** What the selects offer: each view's first page, then each page More appends; a reload starts again from the first. */
  const [deployments, setDeployments] = useState({ items: data.deployments, next: data.next });
  const [principals, setPrincipals] = useState({ items: data.principals, next: data.principalsNext });
  /** Enforcement's quotas as loaded, then as a budget save answers them. */
  const [quotas, setQuotas] = useState(data.quotas);
  /** The stored policy as loaded, then as each save's answer stores it, so a save never reloads the page. */
  const [stored, setStored] = useState<Draft | null>(data.draft as Draft | null);
  const [draft, setDraft] = useState<Draft | null>(data.draft as Draft | null);
  /** Messages show once a save was refused, and then follow the edits so each clears when fixed. */
  const [refused, setRefused] = useState<Partial<Record<Section, boolean>>>({});
  /** The card whose Save the server answered last. */
  const [answered, setAnswered] = useState<Section | null>(null);
  const sent = useRef<Section | null>(null);
  const created = useRef(10_000);
  const newId = () => `n${++created.current}`;
  /** The Roles budgets offer: server pages read through the Settings Role picker route, searched by name. */
  const roles = useRolePages(to('roles.json'));
  useEffect(() => {
    void roles.search('');
    // The Role pages are read once on opening; the Settings route is fixed for this tab.
  }, []);
  /** Take the sections the server stored back into the answered card, in place. */
  useEffect(() => {
    if (!form || form.more) return;
    setAnswered(sent.current);
    if (form.quotas !== undefined) setQuotas(form.quotas as Data['quotas']);
    const sections = form.stored;
    if (!sections) return;
    setStored((held) => held && { ...held, ...sections });
    setDraft((held) => held && { ...held, ...sections });
  }, [form]);

  if (data.problem || !draft || !stored) return <Refusal problem={data.problem} action="Manage the LLM Gateway" />;

  const CURRENCY = data.currency;
  const roleNames = roles.roles.map((role) => role.name);
  const MODEL_REFS = modelPaths(deployments.items);
  const dirty = (k: Section) => SECTIONS[k].some((p) => !same(draft[p], stored[p]));
  const errors = Object.fromEntries((Object.keys(CHECK) as Section[]).map((k) => [k, refused[k] ? CHECK[k](draft, CURRENCY) : {}])) as Record<Section, Errors>;
  const saved = form?.section && !form.problem ? (form.section as Section) : null;
  /** Edit a copy of the draft; state is never changed in place. */
  const edit = (change: (next: Draft) => void) =>
    setDraft((held) => {
      if (!held) return held;
      const next = structuredClone(held);
      change(next);
      return next;
    });
  /** Edit the one row `id` names in the draft's `list`. */
  const row = <K extends Rows>(list: K, id: string, change: (found: Draft[K][number]) => void) =>
    edit((next) => {
      const found = (next[list] as Draft[K][number][]).find((one) => one.id === id);
      if (found) change(found);
    });
  const remove = (list: Rows, id: string) =>
    edit((next) => {
      const rows = next[list] as { id: string }[];
      const at = rows.findIndex((one) => one.id === id);
      if (at >= 0) rows.splice(at, 1);
    });

  /** Check one card and send only its sections. */
  function save(event: FormEvent, k: Section) {
    event.preventDefault();
    const invalid = Object.keys(CHECK[k](draft!, CURRENCY)).length > 0;
    setRefused((held) => ({ ...held, [k]: invalid }));
    if (invalid) return;
    sent.current = k;
    void fetcher.submit({ intent: k, currency: CURRENCY, ...Object.fromEntries(SECTIONS[k].map((p) => [p, JSON.stringify(draft![p])])) }, { method: 'post' });
  }
  function discard(k: Section) {
    setDraft((held) => held && { ...held, ...Object.fromEntries(SECTIONS[k].map((p) => [p, stored![p]])) });
    setRefused((held) => ({ ...held, [k]: false }));
  }
  const principalLabel = (key: string) => principals.items.find((p) => `principal:${p.id}` === key)?.label ?? key.slice('principal:'.length);
  /**
   * Enforcement's quota for the stored budget a row was loaded from, so unsaved edits never change it: `unsaved`
   * for a row not yet saved, `unknown` when status could not be read, and null when status holds no quota for it.
   */
  function enforced(id: string) {
    const budget = stored!.budgets.find((b) => b.id === id);
    if (!budget) return 'unsaved' as const;
    if (!quotas) return 'unknown' as const;
    return (
      quotas.find((q) => {
        if (typeof q.scope === 'string' || !('budget' in q.scope)) return false;
        const b = q.scope.budget;
        const key = b.subject === 'tenant' ? 'tenant' : 'principal' in b.subject ? `principal:${b.subject.principal.principal_id}` : `role:${b.subject.role.role_name}`;
        return key === budget.subject && same(b.target, budget.target) && b.period === (budget.period === 'day' ? 'calendar_day_utc' : 'calendar_month_utc');
      }) ?? null
    );
  }

  const err = (k: Section, key: string) => errors[k][key] && <p className={FIELD_ERROR}>{errors[k][key]}</p>;
  const footer = (k: Section) => (
    <form className={FOOT} onSubmit={(event) => save(event, k)}>
      <span role="status" data-testid={`status-${k}`}>
        {Object.keys(errors[k]).length ? (
          <>
            <span className={BAD}>⊘</span> Not saved: fix the marked fields.
          </>
        ) : answered === k && form?.problem ? (
          <>
            <span className={BAD}>⊘</span> Not saved: {form.problem.title}. {guidance(form.problem)}
          </>
        ) : dirty(k) ? (
          'Unsaved changes.'
        ) : saved === k && form?.at ? (
          <>
            <span className="text-[var(--ok-text)]">✓</span> Saved at {fmtClock(form.at)} UTC.
          </>
        ) : (
          'No changes.'
        )}
      </span>
      <span className="flex gap-2">
        <Button type="button" disabled={!dirty(k)} onClick={() => discard(k)}>
          Discard
        </Button>
        <Button type="submit" variant="primary" disabled={!dirty(k) || fetcher.state !== 'idle'} data-testid={`save-${k}`}>
          Save
        </Button>
      </span>
    </form>
  );
  const removeButton = (list: Rows, id: string) => (
    <Button type="button" size="xs" onClick={() => remove(list, id)}>
      Remove
    </Button>
  );

  return (
    <>
      <Notice title="Each card saves on its own." detail="Enforcement across servers is approximate and can briefly overshoot." />
      <div className="flex flex-wrap items-center gap-2" data-testid="role-pages">
        <label className={SMALL_MUTED} htmlFor="controls-role-search">
          Role pickers
        </label>
        <Input
          id="controls-role-search"
          className="w-60"
          type="search"
          aria-label="Find roles by name"
          placeholder="Find roles by name"
          autoComplete="off"
          onChange={(event) => roles.find(event.currentTarget.value)}
        />
        {roles.next && (
          <Button type="button" onClick={roles.more}>
            More roles
          </Button>
        )}
        {roles.loading ? (
          <span role="status" className={SMALL_MUTED}>
            Loading roles…
          </span>
        ) : (
          roles.problem && (
            <span role="status" className="text-[12.5px] text-[var(--danger-text)]">
              <span aria-hidden="true">⊘</span> Roles: {roles.problem}
            </span>
          )
        )}
      </div>
      {(principals.next || deployments.next) && (
        <div className="flex flex-wrap items-center gap-2">
          {principals.next && (
            <More<Data['principals'][number]>
              list="principals"
              after={principals.next}
              label="More people and services"
              onpage={(items, next) => setPrincipals((held) => ({ items: [...held.items, ...items.filter((p) => !held.items.some((q) => q.id === p.id))], next }))}
            />
          )}
          {deployments.next && (
            <More<Data['deployments'][number]> list="controls" after={deployments.next} label="More deployments" onpage={(items, next) => setDeployments((held) => ({ items: [...held.items, ...items], next }))} />
          )}
        </div>
      )}

      {/* A save's answer replaces its card's draft, so no card is edited while one is pending. */}
      <fieldset disabled={fetcher.state !== 'idle'} className="m-0 flex min-w-0 flex-col gap-4 border-0 p-0">
      <Panel padded={false} title="Limits" description="Requests and tokens per minute, and calls at once" data-testid="limits">
        <DataTable label="Limits" columns={['Caller', 'Applies to', 'Requests / min', 'Tokens / min', 'Concurrent calls', '']}>
          {draft.limits.map((r) => (
            <tr key={r.id}>
              <td className={TD}>
                <Select value={r.subject} onChange={(event) => row('limits', r.id, (found) => void (found.subject = event.target.value))} aria-label="Caller" aria-invalid={!!errors.limits[`${r.id}.subject`]}>
                  <option value="tenant">Whole workspace</option>
                  {principals.items.map((p) => (
                    <option key={p.id} value={`principal:${p.id}`}>
                      {p.label}
                    </option>
                  ))}
                  {extra([r.subject], ['tenant', ...principals.items.map((p) => `principal:${p.id}`)]).map((v) => (
                    <option key={v} value={v}>
                      {principalLabel(v)}
                    </option>
                  ))}
                </Select>
                {err('limits', `${r.id}.subject`)}
              </td>
              <td className={TD}>
                <Select value={r.target} onChange={(event) => row('limits', r.id, (found) => void (found.target = event.target.value))} aria-label="Applies to">
                  <option value="all">All deployments</option>
                  {deployments.items.map((d) => (
                    <option key={d.name} value={`deployment:${d.name}`}>
                      {d.name}, every model
                    </option>
                  ))}
                  {MODEL_REFS.map((m) => (
                    <option key={m} value={`model:${m}`}>
                      {m}
                    </option>
                  ))}
                  {extra([r.target], ['all', ...deployments.items.map((d) => `deployment:${d.name}`), ...MODEL_REFS.map((m) => `model:${m}`)]).map((v) => (
                    <option key={v} value={v}>
                      {v.slice(v.indexOf(':') + 1)}
                    </option>
                  ))}
                </Select>
              </td>
              {LIMIT_FIELDS.map(([f, label]) => (
                <td key={f} className={TD}>
                  <Input
                    className={SHORT}
                    inputMode="numeric"
                    placeholder="No limit"
                    value={r[f]}
                    onChange={(event) => row('limits', r.id, (found) => void (found[f] = event.target.value))}
                    aria-label={label}
                    aria-invalid={!!errors.limits[`${r.id}.${f}`]}
                  />
                  {err('limits', `${r.id}.${f}`)}
                </td>
              ))}
              <td className={TD}>{removeButton('limits', r.id)}</td>
            </tr>
          ))}
          {!draft.limits.length && (
            <tr>
              <td colSpan={6} className={cn(TD, MUTED)}>
                No limits. Every caller is admitted at any rate.
              </td>
            </tr>
          )}
        </DataTable>
        <div className="border-t border-[var(--border-soft)] p-4">
          <Button type="button" onClick={() => edit((next) => void next.limits.push({ id: newId(), subject: 'tenant', target: 'all', rpm: '', tpm: '', concurrent: '' }))}>
            Add limit
          </Button>
        </div>
        {footer('limits')}
      </Panel>

      <Panel padded={false} title="Budgets" description={`Known cost per UTC day or month, in ${CURRENCY}, the workspace's pricing currency`} data-testid="budgets">
        <DataTable label="Budgets" columns={['Who', 'Period', `Amount, ${CURRENCY}`, 'Known cost so far', '']} right={['Known cost so far']}>
          {draft.budgets.map((r) => {
            const q = enforced(r.id);
            const money = (v: string | null | undefined) => (q && typeof q === 'object' && v ? fmtMoney(v, q.currency ?? CURRENCY) : 'unknown');
            return (
              <Fragment key={r.id}>
                <tr>
                  <td className={TD}>
                    <Select value={r.subject} onChange={(event) => row('budgets', r.id, (found) => void (found.subject = event.target.value))} aria-label="Who" aria-invalid={!!errors.budgets[`${r.id}.subject`]}>
                      <option value="tenant">Whole workspace</option>
                      {roleNames.map((p) => (
                        <option key={p} value={`role:${p}`}>
                          Role: {p}
                        </option>
                      ))}
                      {principals.items.map((p) => (
                        <option key={p.id} value={`principal:${p.id}`}>
                          {p.label}
                        </option>
                      ))}
                      {extra([r.subject], ['tenant', ...roleNames.map((p) => `role:${p}`), ...principals.items.map((p) => `principal:${p.id}`)]).map((v) => (
                        <option key={v} value={v}>
                          {v.startsWith('role:') ? `Role: ${v.slice(5)}` : principalLabel(v)}
                        </option>
                      ))}
                    </Select>
                    {err('budgets', `${r.id}.subject`)}
                  </td>
                  <td className={TD}>
                    <Select value={r.period} onChange={(event) => row('budgets', r.id, (found) => void (found.period = event.target.value === 'day' ? 'day' : 'month'))} aria-label="Period">
                      <option value="day">UTC day</option>
                      <option value="month">UTC month</option>
                    </Select>
                  </td>
                  <td className={TD}>
                    <Input
                      className={SHORT}
                      inputMode="decimal"
                      value={r.amount}
                      onChange={(event) => row('budgets', r.id, (found) => void (found.amount = event.target.value))}
                      aria-label={`Amount in ${CURRENCY}`}
                      aria-invalid={!!errors.budgets[`${r.id}.amount`]}
                    />
                    {err('budgets', `${r.id}.amount`)}
                  </td>
                  <td className={NUM} data-testid="spent">
                    {q === 'unsaved' ? <span className={MUTED}>Not saved</span> : q === 'unknown' || (q && !q.consumed) ? 'Unknown' : !q ? '—' : money(q.consumed)}
                  </td>
                  <td className={TD}>{removeButton('budgets', r.id)}</td>
                </tr>
                {q && q !== 'unsaved' && (
                  <tr>
                    <td colSpan={5} className={cn(TD, 'bg-[var(--surface-2)]/50 py-2 text-[12px]', MUTED)} data-testid="budget-enforcement">
                      {q === 'unknown' ? (
                        'Enforcement status could not be read.'
                      ) : (
                        <>
                          Limit {money(q.limit)}, {money(q.remaining)} left · {q.resets_at ? `resets ${fmtWhen(Date.parse(q.resets_at))}` : 'reset unknown'},{' '}
                          {q.refusal_code ? (
                            <>
                              then refused with <code className="font-mono">{q.refusal_code}</code>
                            </>
                          ) : (
                            'then reported, not refused'
                          )}{' '}
                          · {q.approximate ? 'approximate across servers' : 'exact'}, {q.refreshed_at ? `refreshed ${fmtClock(Date.parse(q.refreshed_at))} UTC` : 'never refreshed'}
                        </>
                      )}
                    </td>
                  </tr>
                )}
              </Fragment>
            );
          })}
          {!draft.budgets.length && (
            <tr>
              <td colSpan={5} className={cn(TD, MUTED)}>
                No budgets.
              </td>
            </tr>
          )}
        </DataTable>
        <div className="grid gap-4 border-t border-[var(--border-soft)] p-4">
          <div>
            <Button type="button" onClick={() => edit((next) => void next.budgets.push({ id: newId(), subject: 'tenant', period: 'month', amount: '', target: 'all' }))}>
              Add budget
            </Button>
          </div>
          <fieldset className={FIELDSET}>
            <legend className={LEGEND}>Calls whose cost is unknown</legend>
            <label className={CHOICE}>
              <input className={RADIO} type="radio" name="unknown" checked={draft.unknown.cost === 'allow_unpriced'} onChange={() => edit((next) => void (next.unknown.cost = 'allow_unpriced'))} />
              Admit them as unpriced unless a rejecting budget covers them
            </label>
            <label className={CHOICE}>
              <input className={RADIO} type="radio" name="unknown" checked={draft.unknown.cost === 'reject'} onChange={() => edit((next) => void (next.unknown.cost = 'reject'))} />
              Refuse them
            </label>
            <p className={HINT} data-testid="unpriced-month">
              {data.unpricedMonth === null ? 'Calls without a usable price this month could not be counted.' : `${fmtInt(data.unpricedMonth)} calls this month had no usable price.`} Their cost is unknown and is
              not in the totals above.{' '}
              <Link className={LINK} to={to('gateway', { tab: 'pricing' })}>
                Pricing
              </Link>
            </p>
          </fieldset>
        </div>
        {footer('budgets')}
      </Panel>

      <Panel padded={false} title="Fallback" description="Where a call goes next when its model fails, in order" data-testid="fallback">
        <div className="grid gap-3 p-4">
          {draft.fallback.map((r) => (
            <div className="grid gap-4 rounded-[2px] border border-[var(--border-soft)] p-3 md:grid-cols-[minmax(0,1fr)_minmax(0,2fr)]" key={r.id}>
              <Field id={`scope-${r.id}`} label="When a call is for" error={errors.fallback[`${r.id}.scope`]} className="content-start">
                <Select value={r.scope} onChange={(event) => row('fallback', r.id, (found) => void (found.scope = event.target.value))}>
                  <option value="global">All calls without a more specific rule</option>
                  {OPERATIONS.map(([k, label]) => (
                    <option key={k} value={`operation:${k}`}>
                      Operation: {label}
                    </option>
                  ))}
                  {MODEL_REFS.map((m) => (
                    <option key={m} value={`model:${m}`}>
                      Model: {m}
                    </option>
                  ))}
                  {extra([r.scope], ['global', ...OPERATIONS.map(([k]) => `operation:${k}`), ...MODEL_REFS.map((m) => `model:${m}`)]).map((v) => (
                    <option key={v} value={v}>
                      {scopeLabel(v)}
                    </option>
                  ))}
                </Select>
              </Field>
              <div className="grid content-start gap-1.5">
                <span className={LEGEND}>Try instead, in order</span>
                <ol className="m-0 grid list-none gap-1.5 p-0">
                  {r.candidates.map((candidate, i) => (
                    <li key={i} className="flex items-center gap-1.5">
                      <span className={cn('w-4 font-mono text-[12px]', MUTED)}>{i + 1}</span>
                      <Select
                        className="min-w-0 flex-1 font-mono"
                        value={candidate}
                        onChange={(event) => row('fallback', r.id, (found) => void (found.candidates[i] = event.target.value))}
                        aria-label={`Candidate ${i + 1} for ${scopeLabel(r.scope)}`}
                      >
                        {[...MODEL_REFS, ...extra([candidate], MODEL_REFS)].map((m) => (
                          <option key={m} value={m}>
                            {m}
                          </option>
                        ))}
                      </Select>
                      <Button
                        type="button"
                        disabled={i === 0}
                        onClick={() => row('fallback', r.id, (found) => void found.candidates.splice(i - 1, 2, found.candidates[i], found.candidates[i - 1]))}
                        aria-label={`Move candidate ${i + 1} up`}
                      >
                        ↑
                      </Button>
                      <Button type="button" onClick={() => row('fallback', r.id, (found) => void found.candidates.splice(i, 1))} aria-label={`Remove candidate ${i + 1}`}>
                        Remove
                      </Button>
                    </li>
                  ))}
                </ol>
                {err('fallback', `${r.id}.candidates`)}
                <div className="flex gap-2 pt-1">
                  <Button
                    type="button"
                    disabled={!MODEL_REFS.length}
                    onClick={() => row('fallback', r.id, (found) => void found.candidates.push(MODEL_REFS.find((m) => !found.candidates.includes(m)) ?? MODEL_REFS[0]))}
                  >
                    Add candidate
                  </Button>
                  <Button type="button" variant="danger" onClick={() => remove('fallback', r.id)}>
                    Remove rule
                  </Button>
                </div>
              </div>
            </div>
          ))}
          {!draft.fallback.length && <p className={HINT}>No fallback. A failed call fails.</p>}
          <div>
            <Button type="button" disabled={!MODEL_REFS.length} onClick={() => edit((next) => void next.fallback.push({ id: newId(), scope: 'global', candidates: [MODEL_REFS[0]] }))}>
              Add rule
            </Button>
          </div>
        </div>
        {footer('fallback')}
      </Panel>

      <Panel padded={false} title="Capture" description="What each call publishes to Observe" data-testid="capture">
        <fieldset className={cn(FIELDSET, 'p-4')}>
          <legend className="sr-only">Capture mode</legend>
          {(
            [
              ['disabled', 'Nothing'],
              ['metadata', 'Call metadata, without request or response content'],
              ['payload', 'Metadata and redacted content'],
            ] as const
          ).map(([mode, label]) => (
            <label className={CHOICE} key={mode}>
              <input className={RADIO} type="radio" name="capture" checked={draft.capture.mode === mode} onChange={() => edit((next) => void (next.capture.mode = mode))} />
              {label}
            </label>
          ))}
          {draft.capture.mode === 'payload' && (
            <>
              <div className="flex gap-4 pl-[22px]">
                {(['request', 'response'] as const).map((part) => (
                  <Checkbox key={part} label={part === 'request' ? 'Request' : 'Response'} checked={draft.capture[part]} onChange={(event) => edit((next) => void (next.capture[part] = event.target.checked))} />
                ))}
              </div>
              {err('capture', 'capture.fields')}
            </>
          )}
          <p className={HINT}>
            Captured content is stored ingress and counts in{' '}
            <Link className={LINK} to={to('usage')}>
              Usage
            </Link>{' '}
            as Gateway capture. Reading it needs the gateway payload permission, granted in{' '}
            <Link className={LINK} to={to('roles')}>
              Roles
            </Link>
            .
          </p>
        </fieldset>
        {footer('capture')}
      </Panel>
      </fieldset>
    </>
  );
}

