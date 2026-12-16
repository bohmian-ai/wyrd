import { useEffect, useMemo, useRef, useState } from 'react';
import { Form, Link, Outlet, useFetcher, useLoaderData, useLocation, useMatches, useNavigate, useNavigation } from 'react-router';
import type { LoaderFunctionArgs, ShouldRevalidateFunctionArgs } from 'react-router';
import * as Dialog from '@radix-ui/react-dialog';
import * as Popover from '@radix-ui/react-popover';
import {
  Home,
  Layers,
  Cpu,
  Activity,
  ShieldCheck,
  Database,
  Settings,
  Sun,
  Moon,
  Search,
  X,
  FlaskConical,
  GitPullRequest,
  GitBranch,
  Server,
  ListChecks,
  LayoutDashboard,
  Gauge,
  Globe,
  Rocket,
  SlidersHorizontal,
  Coins,
  CircleUser,
  Users,
  Building2,
  LogIn,
  KeyRound,
  Plug,
  Clock,
  Waypoints,
  LogOut,
  Menu,
  type LucideIcon,
} from 'lucide-react';
import { spanTree, type SpanRows } from 'wyrd-ai-ui/loaders';
import { fmtShortId } from 'wyrd-ai-ui/format';
import { writeInventory } from '$lib/cards-host';
import { tabOf } from '$lib/gateway';
import { requireTenantSession } from '~/server/session';
import { WyrdLogo, cn } from '~/components/ui/primitives';
import { SPAN_FETCHER, ShellFrame, spanReads, type ShellContext } from '~/components/Shell';
import { useThemeMode } from '~/lib/chartTheme';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { currentProfile } from '$lib/server/profile';
import type { loader as spanLoader } from './tenant-observe-span';

/**
 * The shell shows the tenant and who is signed in, which change only with
 * the tenant or after an action; any other navigation in the tenant, a page
 * of one table included, leaves it settled. Each page still checks the
 * session on its own request.
 */
export function shouldRevalidate({ currentParams, nextParams, formMethod, defaultShouldRevalidate }: ShouldRevalidateFunctionArgs) {
  return formMethod || currentParams.tenantKey !== nextParams.tenantKey ? defaultShouldRevalidate : false;
}

/**
 * The name block's person: display name, else username, else email, with the
 * email as the second line. Read from the caller's own `/principals/me`, which
 * refuses a principal that is not a User: one signed in with its API key shows
 * as that, never as its id. The read is shared with a page reading the same
 * profile in this request.
 */
async function identity(session: BrowserSession): Promise<{ name: string; detail: string | null } | null> {
  const read = await currentProfile(session);
  if (!read.ok) return read.problem.status === 403 ? { name: 'API key', detail: null } : null;
  const { display_name, username, email } = read.profile;
  const name = display_name ?? username ?? email;
  return name ? { name, detail: email } : null;
}

export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session } = await requireTenantSession(params.tenantKey ?? '', request);
  return {
    tenant: { key: session.tenantKey, name: session.tenantName },
    /** Partitions this tab's Recent by viewer; never shown. */
    principalId: session.principalId,
    me: (await identity(session)) ?? { name: session.tenantName, detail: session.tenantKey },
  };
}

type ProductId = 'home' | 'registry' | 'verify' | 'review' | 'observe' | 'gateway' | 'bifrost' | 'settings';
/** Where the page is: the path under the tenant without a leading slash, the Card kind it names (an exact CardRef's on a record, the inventory filter on the list), and the Gateway tab. */
type Place = { path: string; kind: string | null; tab: string | undefined };
type Destination = { label: string; to: string; icon: LucideIcon; current: (at: Place) => boolean };
/** One rail entry and its sidebar. `owns` decides which product is current; the products' rules exclude one another, so the first that matches is the only one. */
type Product = { id: ProductId; label: string; icon: LucideIcon; to: string; owns: (at: Place) => boolean; groups: { heading?: string; items: Destination[] }[] };
/** One Recent entry: the record's identity under the tenant, the last full href it was open at, and its loaded name. */
type Recent = { key: string; href: string; label: string };
/** A Run the Experiment workspace reported loaded, by the Recent scope (tenant and viewer) it was reported in, its id, and its name. */
type OpenedRun = { scope: string; run: string; label: string };

const under = (path: string, prefix: string) => path === prefix || path.startsWith(`${prefix}/`);
const REGISTRY_KINDS = ['Service', 'Experiment', 'Verifier'];

/** Every Recent scope this tab keeps starts with this; sign-out removes them all. */
const RECENT_PREFIX = 'wyrd-recent:';
const RECENT_LIMIT = 5;
/** One viewer's Recent in one tenant, by the session's principal id and tenant key. */
const recentScope = (principalId: string, tenantKey: string) => `${RECENT_PREFIX}${encodeURIComponent(principalId)}:${encodeURIComponent(tenantKey)}`;

/** A value at `path` inside loaded route data, or undefined. */
const field = (value: unknown, ...path: string[]): unknown =>
  path.reduce<unknown>((at, key) => (at !== null && typeof at === 'object' ? (at as Record<string, unknown>)[key] : undefined), value);
const text = (value: unknown) => (typeof value === 'string' && value ? value : undefined);
const opened = (value: unknown) => field(value, 'state') === 'populated';

/**
 * The identity of the record a URL under the tenant names: the path plus
 * the query fields that name the record, never a tab, selection, filter or
 * cursor. Null for a URL that names no record. Recent keys entries by it and
 * checks every kept href against it, so it is the one definition of which
 * URLs are records.
 */
function recordKey(path: string, search: URLSearchParams): string | null {
  const only = (names: string[]) => {
    const values = names.map((name) => search.get(name));
    return values.every(Boolean) ? `${path}?${new URLSearchParams(names.map((name, at) => [name, values[at]!]))}` : null;
  };
  if (path === 'cards/detail') {
    // An Experiment's Run is its own record; any other Card ignores `run`.
    return search.get('kind') === 'Experiment' && search.get('run') ? only(['kind', 'name', 'version', 'run']) : only(['kind', 'name', 'version']);
  }
  if (/^(verify\/executions|observe\/traces|observe\/dashboards)\/[^/]+$/.test(path)) return path;
  if (/^repositories\/[^/]+\/pulls\/\d+$/.test(path)) return only(['repository_id']);
  // Each exact Repository version is its own record; `repositories/github/…` is the GitHub install page, not a Repository.
  if (/^repositories\/[^/]+$/.test(path)) return only(['version']);
  return null;
}

/**
 * The record a page under the tenant opened, from the data its loader
 * returned (and, for an Experiment's Run, which the workspace reads in the
 * browser, the Run it reported loaded): its identity and a name a person
 * recognizes. Null for a page that is not a record page or whose record did
 * not open, so a refused or missing record never enters Recent.
 */
function recordOf(path: string, search: URLSearchParams, data: unknown, run: OpenedRun | null): { key: string; label: string } | null {
  const key = recordKey(path, search);
  if (!key) return null;
  if (path === 'cards/detail') {
    const [kind, name, version] = ['kind', 'name', 'version'].map((each) => text(field(data, 'cardRef', each)));
    if (!kind || !name || !version || field(data, 'problem') || !opened(field(data, 'header', 'result'))) return null;
    const asked = kind === 'Experiment' ? search.get('run') : null;
    if (!asked) return { key, label: `${name}@${version}` };
    return run?.run === asked ? { key, label: `${name}@${version} · ${run.label}` } : null;
  }
  if (field(data, 'problem')) return null;
  if (path.startsWith('verify/')) {
    const id = text(field(data, 'executionId'));
    if (!id || !opened(field(data, 'result'))) return null;
    const verifier = text(field(data, 'result', 'data', 'definition', 'data', 'ref', 'name'));
    return { key, label: verifier ? `${verifier} · ${fmtShortId(id)}` : fmtShortId(id) };
  }
  if (path.startsWith('observe/traces/')) {
    const id = text(field(data, 'traceId'));
    const waterfall = field(data, 'waterfall', 'result');
    if (!id || !opened(waterfall)) return null;
    return { key, label: spanTree(field(waterfall, 'data') as SpanRows)[0]?.name || fmtShortId(id) };
  }
  if (path.startsWith('observe/dashboards/')) {
    const title = text(field(data, 'asset', 'title'));
    return title && field(data, 'dashboard') ? { key, label: title } : null;
  }
  const name = text(field(data, 'name'));
  if (!name) return null;
  // A pull request opened only once its review history read returned reviews; a refused or empty history is not a record.
  if (path.includes('/pulls/')) return opened(field(data, 'reviews', 'history')) ? { key, label: `${name} #${String(field(data, 'number'))}` } : null;
  const policy = field(data, 'policy');
  return !field(policy, 'code') && opened(field(policy, 'result')) ? { key, label: `${name}@${search.get('version')}` } : null;
}

const RECENT_ICONS: [RegExp, LucideIcon][] = [
  [/^cards/, Layers],
  [/^verify/, ListChecks],
  [/^observe\/dashboards/, LayoutDashboard],
  [/^observe/, Waypoints],
  [/^repositories\/[^/]+\/pulls/, GitPullRequest],
  [/^repositories/, GitBranch],
];

/**
 * Whether a kept entry is a record of this tenant: a nonempty label, and an
 * href that is already the canonical form of a URL under `base` (nothing a
 * resolver would normalize, so no `..` leaves the tenant) whose record
 * identity is the entry's key.
 */
function validRecent(each: unknown, base: string): each is Recent {
  const [key, href, label] = ['key', 'href', 'label'].map((name) => text(field(each, name)));
  if (!key || !href || !label || !href.startsWith(`${base}/`)) return false;
  const origin = 'http://tenant.invalid';
  const url = new URL(href, origin);
  if (url.origin !== origin || url.hash || `${url.pathname}${url.search}` !== href || !url.pathname.startsWith(`${base}/`)) return false;
  return recordKey(url.pathname.slice(base.length + 1), url.searchParams) === key;
}

/** This scope's kept entries, one per record; storage that is unavailable or holds anything malformed reads as no entries, never another scope's. */
function readRecents(scope: string, base: string): Recent[] {
  try {
    const kept: unknown = JSON.parse(sessionStorage.getItem(scope) ?? '[]');
    if (!Array.isArray(kept)) return [];
    const seen = new Set<string>();
    return kept.filter((each): each is Recent => validRecent(each, base) && !seen.has(each.key) && Boolean(seen.add(each.key))).slice(0, RECENT_LIMIT);
  } catch {
    return [];
  }
}

/** Remove every Recent scope this tab kept, and nothing else. */
function clearRecents() {
  try {
    const keys = Array.from({ length: sessionStorage.length }, (_, at) => sessionStorage.key(at)).filter((key): key is string => key?.startsWith(RECENT_PREFIX) ?? false);
    for (const key of keys) sessionStorage.removeItem(key);
  } catch {
    // storage unavailable: nothing was kept
  }
}

export default function TenantLayout() {
  const { tenant, me, principalId } = useLoaderData<typeof loader>();
  const location = useLocation();
  const navigate = useNavigate();
  const navigation = useNavigation();
  const matches = useMatches();
  const themeMode = useThemeMode();
  const [cmdOpen, setCmdOpen] = useState(false);
  const [cmdQuery, setCmdQuery] = useState('');
  /** Entries are shown only while their scope is the current one, so a switch never renders the previous viewer's or tenant's. */
  const [recents, setRecents] = useState<{ scope: string; entries: Recent[] }>({ scope: '', entries: [] });
  /** The narrow navigation: open until dismissed or until any navigation, Back included. */
  const [navOpen, setNavOpen] = useState(false);
  const [navAt, setNavAt] = useState(location.key);
  if (navAt !== location.key) {
    setNavAt(location.key);
    if (navOpen) setNavOpen(false);
  }
  const navToggle = useRef<HTMLButtonElement>(null);
  const navPanel = useRef<HTMLDivElement>(null);
  /**
   * The Run an Experiment page reported loaded; Recent admits a Run only
   * then, and only in the scope it was reported in, so another viewer's or
   * tenant's Run never enters this one's Recent.
   */
  const [openedRun, setOpenedRun] = useState<OpenedRun | null>(null);
  const scopeAt = useRef('');

  const base = `/t/${encodeURIComponent(tenant.key)}`;
  /** The path under the tenant, without a leading slash. */
  const path = location.pathname.slice(base.length).replace(/^\//, '');
  const search = new URLSearchParams(location.search);
  const kind = search.get('kind');

  const toggleTheme = () => {
    const next = themeMode === 'dark' ? 'light' : 'dark';
    if (next === 'dark') document.documentElement.classList.add('dark');
    else document.documentElement.classList.remove('dark');
    try {
      localStorage.setItem('wyrd-theme', next);
    } catch {
      // ignore storage failure
    }
  };

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault();
        setCmdOpen((o) => !o);
        setCmdQuery('');
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, []);

  /**
   * The viewer Recent is kept for. The shell's own read settles with the
   * tenant, so after another tab signs in as someone else, the pages' own
   * authenticated reads name the new viewer first: every page loader under
   * the tenant reports its session's principal as `viewer`, a trace page's
   * span read and an Observe list's log read report it through the shared
   * span fetcher, and any other read a page makes in the browser reports its
   * answer's through `viewerSeen`.
   * The newest report wins: a read counts in the render that first delivers
   * it (a held loader's data is the same object), so a held route, parent or
   * child, never takes back a viewer a newer read named, and no render shows
   * the previous viewer's Recent once a newer read named another. This shell
   * keeps that viewer until its own read runs again. A record answer counts
   * only when it answers the page's active read, so one asked before the
   * page was read again never names a viewer.
   */
  const spanRead = useFetcher<typeof spanLoader>({ key: SPAN_FETCHER }).data;
  const active = spanReads.active;
  const answersActive = active && spanRead?.seq === active.seq && matches.some((match) => match.data === active.trace);
  const reads = [...matches.map((match) => match.data), answersActive ? spanRead : undefined];
  const newestViewer = (fresh: unknown[], before: unknown[]) => fresh.findLast((each) => !before.includes(each) && text(field(each, 'viewer'))) as { viewer: string } | undefined;
  // The shell's own read, when it runs, is the newest: no held page read or kept span answer is newer.
  const [reported, setReported] = useState({ shell: principalId, reads, viewer: principalId });
  let settled = reported;
  if (reported.shell !== principalId) settled = { shell: principalId, reads, viewer: principalId };
  else if (reads.length !== reported.reads.length || reads.some((each, at) => each !== reported.reads[at])) settled = { ...reported, reads, viewer: newestViewer(reads, reported.reads)?.viewer ?? reported.viewer };
  if (settled !== reported) setReported(settled);
  const viewer = settled.viewer;
  /** Stable for the shell's life: a report made once is never made again because the viewer changed, so it is never re-scoped to the newer viewer. */
  const reports = useMemo<Omit<ShellContext, 'viewer'>>(
    () => ({
      runOpened: (run) => setOpenedRun(run && { scope: scopeAt.current, ...run }),
      viewerSeen: (seen) => setReported((at) => (at.viewer === seen ? at : { ...at, viewer: seen })),
    }),
    []
  );
  const shell = useMemo<ShellContext>(() => ({ viewer, ...reports }), [viewer, reports]);
  const scope = recentScope(viewer, tenant.key);
  scopeAt.current = scope;
  if (openedRun && openedRun.scope !== scope) setOpenedRun(null);
  const run = openedRun?.scope === scope ? openedRun : null;
  /**
   * The record is the deepest match whose data opened one: a pull request's
   * record is its page's, not its pinned review's index child. Data read as
   * another viewer than the current one opens none, so a held page never
   * enters the newer viewer's Recent.
   */
  const record = useMemo(() => {
    for (const match of [...matches].reverse()) {
      const readAs = text(field(match.data, 'viewer'));
      if (readAs && readAs !== viewer) continue;
      const found = recordOf(path, new URLSearchParams(location.search), match.data, run);
      if (found) return found;
    }
    return null;
  }, [matches, path, location.search, run, viewer]);
  const href = location.pathname + location.search;
  /** Either sign-out form (the identity menu's or Account's Session) posting intent=logout to this tenant's Account. */
  const signingOut =
    navigation.state !== 'idle' &&
    navigation.formMethod?.toUpperCase() === 'POST' &&
    navigation.formAction?.split('?')[0] === `${base}/settings/account` &&
    navigation.formData?.get('intent') === 'logout';

  /**
   * Recent: up to five records this viewer opened in this tenant in this tab,
   * newest first, each at the last href it was open at. Labels come from the
   * loaded page, so no request supplies them. Signing out clears every scope
   * before the redirect and keeps the outgoing record from returning.
   */
  useEffect(() => {
    if (signingOut) {
      clearRecents();
      setRecents({ scope, entries: [] });
      return;
    }
    let kept = readRecents(scope, base);
    if (record) {
      kept = [{ key: record.key, href, label: record.label }, ...kept.filter((each) => each.key !== record.key)].slice(0, RECENT_LIMIT);
      try {
        sessionStorage.setItem(scope, JSON.stringify(kept));
      } catch {
        // storage unavailable: show this render's entries only
      }
    }
    setRecents({ scope, entries: kept });
  }, [scope, base, href, record?.key, record?.label, signingOut]);
  const shownRecents = recents.scope === scope ? recents.entries : [];

  /** Opening the narrow navigation moves focus into it; closing it, however, returns focus to its toggle. */
  const navWasOpen = useRef(false);
  useEffect(() => {
    if (navOpen) navPanel.current?.querySelector<HTMLElement>('a[href], button')?.focus();
    else if (navWasOpen.current) navToggle.current?.focus();
    navWasOpen.current = navOpen;
  }, [navOpen]);
  useEffect(() => {
    if (!navOpen) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setNavOpen(false);
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [navOpen]);

  const inventory = (k: 'Service' | 'Experiment' | 'Verifier') => `${base}/cards${writeInventory({ kind: k })}`;
  const at: Place = { path, kind, tab: under(path, 'settings/gateway') ? tabOf(search.get('tab')) : undefined };
  const dest = (label: string, to: string, icon: LucideIcon, current: (at: Place) => boolean): Destination => ({ label, to, icon, current });
  const setting = (label: string, to: string, icon: LucideIcon) => dest(label, `${base}/settings/${to}`, icon, (p) => under(p.path, `settings/${to}`));
  const cards = (p: Place) => under(p.path, 'cards');

  /** The one product list the rail, every sidebar and the narrow navigation render, in rail order. */
  const products: Product[] = [
    { id: 'home', label: 'Home', icon: Home, to: base, owns: () => false, groups: [] },
    {
      id: 'registry',
      label: 'Registry',
      icon: Layers,
      to: `${base}/cards`,
      owns: (p) => cards(p) && p.kind !== 'Verifier',
      groups: [
        {
          items: [
            dest('Services', inventory('Service'), Server, (p) => cards(p) && p.kind === 'Service'),
            dest('Cards', `${base}/cards`, Layers, (p) => cards(p) && !REGISTRY_KINDS.includes(p.kind ?? '')),
            dest('Experiments', inventory('Experiment'), FlaskConical, (p) => cards(p) && p.kind === 'Experiment'),
          ],
        },
      ],
    },
    {
      id: 'verify',
      label: 'Verify',
      icon: ShieldCheck,
      to: `${base}/verify`,
      owns: (p) => under(p.path, 'verify') || (cards(p) && p.kind === 'Verifier'),
      groups: [
        {
          items: [
            dest('Executions', `${base}/verify`, ListChecks, (p) => under(p.path, 'verify')),
            dest('Verifiers', inventory('Verifier'), ShieldCheck, (p) => cards(p) && p.kind === 'Verifier'),
          ],
        },
      ],
    },
    {
      id: 'review',
      label: 'Review',
      icon: GitPullRequest,
      to: `${base}/repositories`,
      owns: (p) => under(p.path, 'repositories'),
      groups: [{ items: [dest('Repositories', `${base}/repositories`, GitBranch, (p) => under(p.path, 'repositories'))] }],
    },
    {
      id: 'observe',
      label: 'Observe',
      icon: Activity,
      to: `${base}/observe`,
      owns: (p) => under(p.path, 'observe') || under(p.path, 'rum'),
      groups: [
        {
          items: [
            dest('Overview', `${base}/observe/overview`, Gauge, (p) => under(p.path, 'observe/overview')),
            dest('Traces', `${base}/observe`, Waypoints, (p) => p.path === 'observe' || under(p.path, 'observe/traces')),
            dest('Browser', `${base}/rum`, Globe, (p) => under(p.path, 'rum')),
            dest('Dashboards', `${base}/observe/dashboards`, LayoutDashboard, (p) => under(p.path, 'observe/dashboards')),
          ],
        },
      ],
    },
    {
      id: 'gateway',
      label: 'Gateway',
      icon: Cpu,
      to: `${base}/settings/gateway`,
      owns: (p) => under(p.path, 'settings/gateway'),
      groups: [
        {
          items: (
            [
              ['Overview', 'overview', Gauge],
              ['Deployments', 'deployments', Rocket],
              ['Controls', 'controls', SlidersHorizontal],
              ['Pricing', 'pricing', Coins],
            ] as const
          ).map(([label, tab, icon]) => dest(label, `${base}/settings/gateway?tab=${tab}`, icon, (p) => p.tab === tab)),
        },
      ],
    },
    {
      id: 'bifrost',
      label: 'Bifrost',
      icon: Database,
      to: `${base}/query`,
      owns: (p) => under(p.path, 'query'),
      groups: [{ items: [dest('Query', `${base}/query`, Database, (p) => under(p.path, 'query'))] }],
    },
    {
      id: 'settings',
      label: 'Settings',
      icon: Settings,
      to: `${base}/settings/people`,
      owns: (p) => under(p.path, 'settings') && !under(p.path, 'settings/gateway'),
      groups: [
        { heading: 'Account', items: [setting('Account', 'account', CircleUser)] },
        {
          heading: 'Workspace',
          items: [
            setting('People', 'people', Users),
            setting('Roles', 'roles', ShieldCheck),
            setting('Service accounts', 'service-accounts', Building2),
            setting('Sign-in', 'sign-in', LogIn),
            setting('Secrets', 'secrets', KeyRound),
            setting('Integrations', 'integrations', Plug),
            setting('Usage', 'usage', Gauge),
            setting('Data expiration', 'expiration', Clock),
          ],
        },
      ],
    },
  ];
  // Home lists the other six products.
  products[0].groups = [{ items: products.slice(1, 7).map((p) => dest(p.label, p.to, p.icon, () => false)) }];

  const current = products.find((p) => p.owns(at)) ?? products[0];
  const destination = current.groups.flatMap((g) => g.items).find((d) => d.current(at));
  /** A page that draws its own location row and status line says so in its route handle. */
  const ownFrame = matches.some((match) => (match.handle as { frame?: boolean } | undefined)?.frame);

  const initials = (/\s/.test(me.name.trim())
    ? me.name
        .trim()
        .split(/\s+/)
        .map((p) => p[0])
        .join('')
    : me.name.trim()
  )
    .slice(0, 2)
    .toUpperCase();

  const experiments = inventory('Experiment');
  const commands = [
    { id: 'home', label: 'Go to Home', hint: base, run: () => navigate(base) },
    { id: 'cards', label: 'Go to Cards', hint: `${base}/cards`, run: () => navigate(`${base}/cards`) },
    { id: 'experiments', label: 'Go to Experiments', hint: experiments, run: () => navigate(experiments) },
    { id: 'observe', label: 'Go to Observe · Traces', hint: `${base}/observe`, run: () => navigate(`${base}/observe`) },
    { id: 'verify', label: 'Go to Verify · Executions', hint: `${base}/verify`, run: () => navigate(`${base}/verify`) },
    { id: 'query', label: 'Go to Query', hint: `${base}/query`, run: () => navigate(`${base}/query`) },
    { id: 'theme', label: `Switch to ${themeMode === 'dark' ? 'light' : 'dark'} mode`, hint: 'Appearance', run: toggleTheme },
  ].filter((c) => c.label.toLowerCase().includes(cmdQuery.toLowerCase()));

  const openPalette = () => {
    setCmdQuery('');
    setCmdOpen(true);
  };

  const rail = (p: Product) => {
    const Icon = p.icon;
    const active = p.id === current.id;
    return (
      <Link
        key={p.id}
        to={p.to}
        title={p.label}
        aria-current={active ? 'page' : undefined}
        className={cn(
          'relative grid h-[42px] w-[44px] place-items-center content-center gap-[3px] rounded-[2px] text-[9.5px] font-medium tracking-[0.01em] no-underline',
          active
            ? 'bg-[var(--surface-hover)] text-[var(--text)] before:absolute before:top-[11px] before:bottom-[11px] before:-left-[4px] before:w-[2px] before:bg-[var(--declare)] before:content-[""]'
            : 'text-[var(--muted)] hover:bg-[var(--surface-2)] hover:text-[var(--text)]'
        )}
      >
        <Icon className="h-4 w-4" aria-hidden="true" />
        <span>{p.label}</span>
      </Link>
    );
  };

  const row = 'flex h-7 items-center gap-2 rounded-[2px] mx-1.5 px-1.5 text-[13px] no-underline';
  const heading = 'm-0 mx-3 mt-3.5 mb-1 text-[11px] font-medium tracking-[0.02em] text-[var(--muted)]';

  return (
    // --side-w is the sidebar width the status line extends under; the narrow layout folds the sidebar away.
    <div className="flex h-dvh overflow-hidden bg-[var(--bg)] text-[var(--text)] [--side-w:212px] max-md:[--side-w:0px]">
      {/* Narrow screens: the open navigation covers the page; a press beside it dismisses it. */}
      {navOpen && <div aria-hidden="true" data-nav-backdrop onClick={() => setNavOpen(false)} className="fixed inset-0 z-30 bg-black/40 md:hidden" />}
      <div
        id="tenant-nav"
        ref={navPanel}
        className={cn('h-full flex-none md:flex', navOpen ? 'flex max-md:fixed max-md:inset-y-0 max-md:left-0 max-md:z-40 max-md:border-r max-md:border-[var(--border)]' : 'hidden')}
      >
        {/* Product rail */}
        <div className="flex h-full w-[52px] flex-none flex-col items-center border-r border-[var(--border-soft)] bg-[var(--bg)] pt-2.5 pb-2">
          <Link to={base} aria-label="Wyrd home" className="mb-3 grid h-[22px] w-[22px] place-items-center no-underline">
            <WyrdLogo size={22} />
          </Link>
          <nav aria-label="Products" className="flex min-h-0 flex-1 flex-col items-center gap-0.5">
            {products.slice(0, 7).map(rail)}
            <span className="flex-1" />
            {rail(products[7])}
          </nav>
          <Popover.Root>
            <Popover.Trigger asChild>
              <button
                type="button"
                aria-label={`Signed in as ${me.name}`}
                className="mt-1.5 grid h-[22px] w-[22px] place-items-center rounded-full border-0 bg-[var(--surface-hover)] text-[10px] font-semibold text-[var(--text)] cursor-pointer"
              >
                {initials}
              </button>
            </Popover.Trigger>
            <Popover.Portal>
              <Popover.Content
                side="right"
                align="end"
                sideOffset={8}
                className="z-50 w-[220px] rounded-[2px] border border-[var(--border)] bg-[var(--surface)] p-1 text-[13px] focus:outline-none"
              >
                <div className="border-b border-[var(--border-soft)] px-2.5 pt-1.5 pb-2 leading-tight">
                  <b className="block truncate font-semibold text-[var(--text)]">{me.name}</b>
                  {me.detail && <span className="block truncate text-[11.5px] text-[var(--muted)]">{me.detail}</span>}
                </div>
                <Popover.Close asChild>
                  <Link to={`${base}/settings/account`} className="mt-1 flex h-7 items-center gap-2 rounded-[2px] px-2.5 text-[var(--text)] no-underline hover:bg-[var(--surface-hover)]">
                    <CircleUser className="h-3.5 w-3.5 text-[var(--muted)]" aria-hidden="true" />
                    Account
                  </Link>
                </Popover.Close>
                <button
                  type="button"
                  onClick={toggleTheme}
                  className="flex h-7 w-full items-center gap-2 rounded-[2px] border-0 bg-transparent px-2.5 text-left text-[13px] text-[var(--text)] hover:bg-[var(--surface-hover)] cursor-pointer"
                >
                  {themeMode === 'dark' ? <Sun className="h-3.5 w-3.5 text-[var(--muted)]" aria-hidden="true" /> : <Moon className="h-3.5 w-3.5 text-[var(--muted)]" aria-hidden="true" />}
                  Switch to {themeMode === 'dark' ? 'light' : 'dark'} mode
                </button>
                <Form method="post" action={`${base}/settings/account`}>
                  <input type="hidden" name="intent" value="logout" />
                  <button
                    type="submit"
                    className="flex h-7 w-full items-center gap-2 rounded-[2px] border-0 bg-transparent px-2.5 text-left text-[13px] text-[var(--text)] hover:bg-[var(--surface-hover)] cursor-pointer"
                  >
                    <LogOut className="h-3.5 w-3.5 text-[var(--muted)]" aria-hidden="true" />
                    Sign out
                  </button>
                </Form>
              </Popover.Content>
            </Popover.Portal>
          </Popover.Root>
        </div>

        {/* Product sidebar; on wide screens it stops above the status line, which runs beneath it. */}
        <div className="flex h-full w-[212px] flex-none flex-col border-r border-[var(--border-soft)] bg-[var(--nav-surface)] md:h-[calc(100%-24px)]">
          <div className="flex h-10 flex-none items-center gap-2 border-b border-[var(--border-soft)] pr-2.5 pl-3 text-[13px] font-semibold">
            <span className="min-w-0 flex-1 truncate" title={tenant.key}>
              {tenant.name}
            </span>
            <button
              type="button"
              aria-label="Close navigation"
              onClick={() => setNavOpen(false)}
              className="grid h-7 w-7 flex-none place-items-center rounded-[2px] border-0 bg-transparent text-[var(--muted)] hover:bg-[var(--surface-2)] hover:text-[var(--text)] cursor-pointer md:hidden"
            >
              <X className="h-4 w-4" aria-hidden="true" />
            </button>
          </div>
          <button
            type="button"
            onClick={openPalette}
            className="mx-2 mt-2 mb-1 flex h-7 flex-none items-center gap-2 rounded-[2px] border-0 bg-[var(--surface)] px-2 text-left text-[13px] text-[var(--muted)] hover:text-[var(--text)] cursor-pointer"
          >
            <Search className="h-3.5 w-3.5" aria-hidden="true" />
            <span className="flex-1">Jump to…</span>
            <kbd className="rounded-[2px] border border-[var(--border)] px-1 font-mono text-[10.5px] text-[var(--muted)]">⌘K</kbd>
          </button>
          <div className="flex min-h-0 flex-1 flex-col overflow-y-auto pb-2">
            <nav aria-label={`${current.label} destinations`} className="flex flex-col">
              <h4 className={heading}>{current.label}</h4>
              {current.groups.map((group, n) => (
                <div key={n} className="flex flex-col">
                  {group.heading && <h4 className={cn(heading, 'mt-3')}>{group.heading}</h4>}
                  {group.items.map((d) => {
                    const Icon = d.icon;
                    const here = d === destination;
                    return (
                      <Link
                        key={d.label}
                        to={d.to}
                        aria-current={here ? 'page' : undefined}
                        className={cn(
                          row,
                          here
                            ? 'relative bg-[var(--surface-hover)] font-medium text-[var(--text)] before:absolute before:top-[6px] before:bottom-[6px] before:-left-[6px] before:w-[2px] before:bg-[var(--declare)] before:content-[""]'
                            : 'text-[var(--muted)] hover:bg-[var(--surface-2)] hover:text-[var(--text)]'
                        )}
                      >
                        <Icon className="h-3.5 w-3.5 flex-none" aria-hidden="true" />
                        <span className="truncate">{d.label}</span>
                      </Link>
                    );
                  })}
                </div>
              ))}
            </nav>
            {shownRecents.length > 0 && (
              <nav aria-label="Recent" className="flex flex-col">
                <h4 className={cn(heading, 'mt-4')} title="Records previously opened in this tab">
                  Recent
                </h4>
                {shownRecents.map((r) => {
                  const Icon = RECENT_ICONS.find(([test]) => test.test(r.key))?.[1] ?? Layers;
                  return (
                    <Link key={r.key} to={r.href} title={r.label} className={cn(row, 'h-[26px] text-[12px] text-[var(--muted)] hover:bg-[var(--surface-2)] hover:text-[var(--text)]')}>
                      <Icon className="h-3.5 w-3.5 flex-none" aria-hidden="true" />
                      <span className="truncate">{r.label}</span>
                    </Link>
                  );
                })}
              </nav>
            )}
          </div>
        </div>
      </div>

      <div className="flex h-full min-w-0 flex-1 flex-col">
        {/* Narrow screens fold the rail and sidebar behind one toggle, beside the tenant's name. */}
        <div className="flex h-10 flex-none items-center gap-2 border-b border-[var(--border-soft)] bg-[var(--bg)] px-2 text-[13px] font-semibold md:hidden">
          <button
            ref={navToggle}
            type="button"
            aria-expanded={navOpen}
            aria-controls="tenant-nav"
            aria-label="Navigation"
            onClick={() => setNavOpen(!navOpen)}
            className="grid h-7 w-7 flex-none place-items-center rounded-[2px] border-0 bg-transparent text-[var(--muted)] hover:bg-[var(--surface-2)] hover:text-[var(--text)] cursor-pointer"
          >
            <Menu className="h-4 w-4" aria-hidden="true" />
          </button>
          <span className="truncate" title={tenant.key}>
            {tenant.name}
          </span>
        </div>
        <main id="main" className="min-h-0 min-w-0 flex-1 bg-[var(--surface)]">
          {ownFrame ? (
            <Outlet context={shell} />
          ) : (
            <ShellFrame crumbs={[{ label: current.label, to: current.to }, ...(destination && current.id !== 'home' ? [{ label: destination.label }] : [])]}>
              <Outlet context={shell} />
            </ShellFrame>
          )}
        </main>
      </div>

      {/* Accessible ⌘K Command Palette via Radix Dialog */}
      <Dialog.Root open={cmdOpen} onOpenChange={setCmdOpen}>
        <Dialog.Portal>
          <Dialog.Overlay className="fixed inset-0 z-50 bg-black/50" />
          <Dialog.Content
            aria-describedby={undefined}
            className="fixed top-[14vh] left-1/2 z-50 w-full max-w-[460px] -translate-x-1/2 overflow-hidden rounded-[2px] border border-[var(--border)] bg-[var(--surface)] shadow-2xl focus:outline-none"
          >
            <Dialog.Title className="sr-only">Command palette</Dialog.Title>
            <div className="flex items-center gap-2 border-b border-[var(--border-soft)] px-3.5 py-2.5">
              <Search className="h-4 w-4 text-[var(--muted)]" />
              <input
                autoFocus
                value={cmdQuery}
                onChange={(e) => setCmdQuery(e.target.value)}
                placeholder="Jump to a screen or command…"
                className="w-full bg-transparent text-[13px] text-[var(--text)] placeholder:text-[var(--muted)] focus:outline-none"
              />
              <Dialog.Close asChild>
                <button type="button" className="border-0 bg-transparent text-[var(--muted)] hover:text-[var(--text)] cursor-pointer">
                  <X className="h-4 w-4" />
                </button>
              </Dialog.Close>
            </div>
            <div className="max-h-[300px] overflow-y-auto p-1.5">
              {commands.map((cmd) => (
                <button
                  key={cmd.id}
                  type="button"
                  onClick={() => {
                    cmd.run();
                    setCmdOpen(false);
                  }}
                  className="flex w-full items-center justify-between rounded-[2px] border-0 bg-transparent px-3 py-2 text-left text-[13px] text-[var(--text)] hover:bg-[var(--declare-soft)] hover:text-[var(--declare)] cursor-pointer"
                >
                  <span>{cmd.label}</span>
                  <span className="font-mono text-[11px] text-[var(--muted)]">{cmd.hint}</span>
                </button>
              ))}
            </div>
          </Dialog.Content>
        </Dialog.Portal>
      </Dialog.Root>
    </div>
  );
}
