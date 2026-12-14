import { useEffect, useRef, useState } from 'react';
import { useParams } from 'react-router';
import type { CardTypes } from 'wyrd-ai';
import { operationName } from '$lib/access';
import { Button, Field, Input, Select, cn } from '~/components/ui/primitives';
import { HINT } from './parts';

type Role = CardTypes.RoleView;
type Pages = { roles: Role[]; next: string | null; loading: boolean; problem: string | null };

/**
 * The Role pages one picker has read from Settings' `roles.json`: the first
 * page or a name-prefix search, then each page More appends. A search resets
 * the continuation; an answer that arrives after a newer search is dropped. A
 * refusal or outage is kept as its title, never shown as no Roles.
 */
export function useRolePages(endpoint: string) {
  const [pages, setPages] = useState<Pages>({ roles: [], next: null, loading: true, problem: null });
  const q = useRef('');
  const latest = useRef(0);
  const typing = useRef<ReturnType<typeof setTimeout>>(undefined);

  /** One page, or the title of why it was not read. */
  async function read(query: Record<string, string>): Promise<CardTypes.RoleList | string> {
    const params = new URLSearchParams(Object.entries(query).filter(([, value]) => value));
    try {
      const response = await fetch(`${endpoint}${params.size ? `?${params}` : ''}`);
      const body = (await response.json().catch(() => null)) as (CardTypes.RoleList & { title?: unknown }) | null;
      if (response.ok && body) return body;
      return typeof body?.title === 'string' ? body.title : 'Roles not loaded';
    } catch {
      return 'Roles not loaded';
    }
  }
  async function load(query: Record<string, string>, append: boolean): Promise<readonly Role[]> {
    const mine = ++latest.current;
    setPages((held) => ({ ...held, loading: true }));
    const page = await read(query);
    if (mine !== latest.current) return [];
    setPages((held) =>
      typeof page === 'string'
        ? { roles: append ? held.roles : [], next: append ? held.next : null, loading: false, problem: page }
        : { roles: [...(append ? held.roles : []), ...page.roles], next: page.next_cursor ?? null, loading: false, problem: null },
    );
    return typeof page === 'string' ? [] : page.roles;
  }
  return {
    ...pages,
    /** Replace the list with the first page of Roles whose name starts with `text`, or of every Role when blank. */
    search: (text: string) => load({ q: (q.current = text.trim()) }, false),
    /** Search for `text` once typing pauses. */
    find(text: string) {
      clearTimeout(typing.current);
      typing.current = setTimeout(() => void load({ q: (q.current = text.trim()) }, false), 200);
    },
    /** Append the page after the last one read, for the same search. */
    more: () => void (pages.next && load({ q: q.current, after: pages.next }, true)),
    /** Exactly the Role `name`, wherever it falls in the pages; `undefined` when there is none or the read failed. */
    async exact(name: string): Promise<Role | undefined> {
      const page = await read({ name });
      return typeof page === 'string' ? undefined : page.roles[0];
    },
  };
}

/**
 * Choose one Role, from server pages of the tenant's Roles: the first page on
 * opening, a literal name-prefix search, and More for the next page. The
 * chosen Role stays offered when a search does not list it, and `initial` is
 * chosen by its exact name even when it is not on the first page. Loading and
 * a refused read show here; neither reads as having no Roles. `choices` lists
 * each Role with its description; `select` is one compact control. `exclude`
 * names Roles this form may not grant.
 */
export function RolePicker({ pick = 'select', exclude = [], initial }: { pick?: 'choices' | 'select'; exclude?: readonly string[]; initial?: string }) {
  const { tenantKey = '' } = useParams();
  const pages = useRolePages(`/t/${encodeURIComponent(tenantKey)}/settings/roles.json`);
  const [chosen, setChosen] = useState<Role>();
  const offered = pages.roles.filter((role) => !exclude.includes(role.name));
  const listed = chosen && !offered.some((role) => role.name === chosen.name) ? [chosen, ...offered] : offered;
  const choose = (name: string) => setChosen(listed.find((role) => role.name === name));

  useEffect(() => {
    let live = true;
    void (async () => {
      const first = await pages.search('');
      if (!initial || !live) return;
      const role = first.find((one) => one.name === initial) ?? (await pages.exact(initial));
      if (role && live) setChosen((held) => held ?? role);
    })();
    return () => {
      live = false;
    };
    // The picker reads once on opening; its endpoint and `initial` are fixed for its life.
  }, []);

  return (
    <div className="grid gap-2">
      <Input
        type="search"
        aria-label="Find roles by name"
        placeholder="Find roles by name"
        autoComplete="off"
        onChange={(event) => pages.find(event.currentTarget.value)}
        onKeyDown={(event) => event.key === 'Enter' && event.preventDefault()}
      />
      {pick === 'choices' ? (
        <fieldset className="m-0 grid min-w-0 gap-1.5 border-0 p-0">
          <legend className="mb-1.5 p-0 text-[12.5px] font-medium text-[var(--text)]">Role</legend>
          {listed.map((candidate) => (
            <label
              key={candidate.name}
              className={cn(
                'flex cursor-pointer items-start gap-2.5 rounded-[2px] border px-3 py-2 text-[13px] text-[var(--text)]',
                chosen?.name === candidate.name ? 'border-[var(--selected-border)] bg-[var(--selected)]' : 'border-[var(--border)] bg-[var(--surface)] hover:bg-[var(--surface-hover)]'
              )}
            >
              <input
                type="radio"
                name="role"
                value={candidate.name}
                required
                checked={chosen?.name === candidate.name}
                onChange={() => choose(candidate.name)}
                className="mt-0.5 h-3.5 w-3.5 shrink-0 cursor-pointer accent-[var(--declare)]"
              />
              <span className="min-w-0">
                <b className="block font-medium">{candidate.name}</b>
                {candidate.description && <span className="block text-[12.5px] text-[var(--muted)]">{candidate.description}</span>}
              </span>
            </label>
          ))}
        </fieldset>
      ) : (
        <Field label="Role" hint={chosen && <span data-role-operations>{chosen.description ?? chosen.operations.map(operationName).join(', ')}</span>}>
          <Select name="role" required value={chosen?.name ?? ''} onChange={(event) => choose(event.currentTarget.value)}>
            <option value="" disabled>
              Choose a role
            </option>
            {listed.map((candidate) => (
              <option key={candidate.name} value={candidate.name}>
                {candidate.name}
              </option>
            ))}
          </Select>
        </Field>
      )}
      <div className="flex flex-wrap items-center gap-2" data-role-pages>
        {pages.loading ? (
          <span role="status" className={HINT}>
            Loading roles…
          </span>
        ) : pages.problem ? (
          <span role="status" className="text-[12.5px] text-[var(--danger-text)]">
            <span aria-hidden="true">⊘</span> {pages.problem}
          </span>
        ) : (
          !listed.length && <span className={HINT}>No role name starts with that.</span>
        )}
        {pages.next && (
          <Button type="button" size="xs" onClick={pages.more}>
            More roles
          </Button>
        )}
      </div>
    </div>
  );
}
