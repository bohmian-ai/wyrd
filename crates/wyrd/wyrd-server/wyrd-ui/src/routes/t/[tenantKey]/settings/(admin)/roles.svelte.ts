/**
 * The Role pages one Role picker has read from Settings' `roles.json`: the
 * first page or a name-prefix search, then each page More appends. A search
 * resets the continuation; an answer that arrives after a newer search is
 * dropped. A refusal or outage is kept as its title, never shown as no Roles.
 */
import type { CardTypes } from 'wyrd-ai';

type Role = CardTypes.RoleView;

export class RolePages {
  roles = $state<Role[]>([]);
  next = $state<string | null>(null);
  loading = $state(false);
  problem = $state<string | null>(null);
  #endpoint: string;
  #q = '';
  #latest = 0;
  #typing: ReturnType<typeof setTimeout> | undefined;

  /** Pages read from `endpoint`, the tenant's `settings/roles.json`. */
  constructor(endpoint: string) {
    this.#endpoint = endpoint;
  }

  /** Replace the list with the first page of Roles whose name starts with `q`, or of every Role when blank. */
  search(q: string) {
    this.#q = q.trim();
    return this.#load({ q: this.#q }, false);
  }

  /** Search for `q` once typing pauses. */
  find(q: string) {
    clearTimeout(this.#typing);
    this.#typing = setTimeout(() => void this.search(q), 200);
  }

  /** Append the page after the last one read, for the same search. */
  more() {
    return this.next ? this.#load({ q: this.#q, after: this.next }, true) : Promise.resolve();
  }

  /** Exactly the Role `name`, wherever it falls in the pages; `null` when there is none or the read failed. */
  async exact(name: string): Promise<Role | null> {
    return (await this.#read({ name }))?.roles[0] ?? null;
  }

  async #load(query: Record<string, string>, append: boolean) {
    const mine = ++this.#latest;
    this.loading = true;
    const page = await this.#read(query);
    if (mine !== this.#latest) return;
    this.loading = false;
    if (!page) {
      if (!append) [this.roles, this.next] = [[], null];
      return;
    }
    this.roles = [...(append ? this.roles : []), ...page.roles];
    this.next = page.next_cursor ?? null;
  }

  async #read(query: Record<string, string>): Promise<CardTypes.RoleList | null> {
    const params = new URLSearchParams(Object.entries(query).filter(([, value]) => value));
    try {
      const response = await fetch(`${this.#endpoint}${params.size ? `?${params}` : ''}`);
      const body = (await response.json().catch(() => null)) as (CardTypes.RoleList & { title?: unknown }) | null;
      if (response.ok && body) {
        this.problem = null;
        return body;
      }
      this.problem = typeof body?.title === 'string' ? body.title : 'Roles not loaded';
    } catch {
      this.problem = 'Roles not loaded';
    }
    return null;
  }
}
