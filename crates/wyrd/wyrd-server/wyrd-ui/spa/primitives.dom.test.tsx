// @vitest-environment jsdom
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { expect, test, vi } from 'vitest';
import { QueryClientProvider, useQuery } from '@tanstack/react-query';
import { createMemoryHistory, RouterProvider } from '@tanstack/react-router';
import { PasswordInput } from '@spa/components/settings/controls';
import { CodeBlock } from '@spa/components/ui/CodeBlock';
import { HoldRegion } from '@spa/components/FacetRail';
import { Field, Input, SelectMenu } from '@spa/components/ui/core';
import { credentialsQueryOptions, profileQueryOptions, queryKeys } from '@spa/lib/queries';
import { SessionController } from '@spa/lib/session';
import { createSpaRouter } from './router';

function render(node: React.ReactNode) {
  const container = document.createElement('div');
  document.body.appendChild(container);
  const root = createRoot(container);
  act(() => {
    root.render(node);
  });
  return {
    container,
    rerender: (next: React.ReactNode) => {
      act(() => {
        root.render(next);
      });
    },
    unmount: () => {
      act(() => {
        root.unmount();
      });
      container.remove();
    },
  };
}

test('Field programmatically associates labels with Input and PasswordInput with or without explicit id', () => {
  const view = render(
    <div>
      <Field label="Username">
        <Input name="username" />
      </Field>
      <Field label="Password">
        <PasswordInput name="password" />
      </Field>
      <Field id="workspace-id" label="Workspace" error="Required">
        <Input name="workspace" />
      </Field>
    </div>,
  );
  try {
    const labels = [...view.container.querySelectorAll('label')];
    expect(labels).toHaveLength(3);

    const usernameLabel = labels[0];
    const usernameInput = view.container.querySelector('input[name="username"]') as HTMLInputElement;
    expect(usernameLabel.htmlFor).toBeTruthy();
    expect(usernameInput.id).toBe(usernameLabel.htmlFor);

    const passwordLabel = labels[1];
    const passwordInput = view.container.querySelector('input[name="password"]') as HTMLInputElement;
    expect(passwordLabel.htmlFor).toBeTruthy();
    expect(passwordInput.id).toBe(passwordLabel.htmlFor);

    const workspaceLabel = labels[2];
    const workspaceInput = view.container.querySelector('input[name="workspace"]') as HTMLInputElement;
    expect(workspaceLabel.htmlFor).toBe('workspace-id');
    expect(workspaceInput.id).toBe('workspace-id');
    expect(view.container.querySelector('[role="alert"]')?.textContent).toBe('Required');
  } finally {
    view.unmount();
  }
});

/**
 * jsdom has neither `showPopover` nor layout, so showing is recorded and each `observe` reports one size.
 * Its stylesheet does hide every `[popover]`, and nothing hidden takes focus, so showing also sets `display`.
 */
function stubPopovers() {
  const prototype = HTMLElement.prototype;
  Object.assign(prototype, {
    showPopover(this: HTMLElement) {
      this.dataset.shown = 'true';
      this.style.display = 'block';
    },
    hidePopover(this: HTMLElement) {
      delete this.dataset.shown;
      this.style.removeProperty('display');
    },
  });
  vi.stubGlobal(
    'ResizeObserver',
    class {
      constructor(private readonly report: () => void) {}
      observe() {
        this.report();
      }
      disconnect() {}
    },
  );
  return () => {
    Reflect.deleteProperty(prototype, 'showPopover');
    Reflect.deleteProperty(prototype, 'hidePopover');
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  };
}

test('an open menu leaves its clipping ancestors, flips above a low button, and stays inside the window', () => {
  const restore = stubPopovers();
  vi.spyOn(document.documentElement, 'clientWidth', 'get').mockReturnValue(390);
  vi.spyOn(document.documentElement, 'clientHeight', 'get').mockReturnValue(800);
  vi.spyOn(HTMLElement.prototype, 'offsetWidth', 'get').mockReturnValue(200);
  vi.spyOn(HTMLElement.prototype, 'offsetHeight', 'get').mockReturnValue(260);
  const button = vi.spyOn(HTMLButtonElement.prototype, 'getBoundingClientRect');
  const view = render(<SelectMenu ariaLabel="Mark" value="line" options={[{ value: 'line', label: 'Line' }]} onChange={() => {}} />);
  try {
    button.mockReturnValue(new DOMRect(20, 100, 80, 32));
    act(() => view.container.querySelector('button')?.click());
    const panel = view.container.querySelector('[role="dialog"]') as HTMLElement;
    expect(panel.getAttribute('popover')).toBe('manual');
    expect(panel.dataset.shown).toBe('true');
    expect([panel.style.left, panel.style.top]).toEqual(['20px', '138px']);

    button.mockReturnValue(new DOMRect(300, 700, 80, 32));
    window.dispatchEvent(new Event('resize'));
    expect([panel.style.left, panel.style.top]).toEqual(['182px', '434px']);
  } finally {
    view.unmount();
    restore();
  }
});

test('SelectMenu opens on its value, skips disabled options, and returns focus on a pick or Escape', () => {
  const restore = stubPopovers();
  const onChange = vi.fn();
  const outerKey = vi.fn();
  window.addEventListener('keydown', outerKey);
  const view = render(
    <SelectMenu
      ariaLabel="Aggregation"
      prefix="View"
      value="avg"
      options={[
        { value: 'avg', label: 'Average' },
        { value: 'sum', label: 'Sum', disabled: true },
        { value: 'max', label: 'Max' },
      ]}
      onChange={onChange}
    />,
  );
  const press = (key: string) =>
    act(() => {
      document.activeElement?.dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true, cancelable: true }));
    });
  try {
    const trigger = view.container.querySelector('button') as HTMLButtonElement;
    expect(trigger.textContent).toBe('ViewAverage');
    act(() => trigger.click());
    expect(document.activeElement?.textContent).toBe('Average');
    expect(document.activeElement?.getAttribute('aria-selected')).toBe('true');

    press('ArrowDown');
    expect(document.activeElement?.textContent).toBe('Max');
    outerKey.mockClear();
    press('Escape');
    // One Escape closes the menu only, not the record or dialog around it.
    expect(outerKey).not.toHaveBeenCalled();
    expect(view.container.querySelector('[role="listbox"]')).toBeNull();
    expect(document.activeElement).toBe(trigger);
    expect(onChange).not.toHaveBeenCalled();

    act(() => trigger.click());
    act(() => [...view.container.querySelectorAll<HTMLButtonElement>('[role="option"]')][2].click());
    expect(onChange.mock.calls).toEqual([['max']]);
    expect(view.container.querySelector('[role="listbox"]')).toBeNull();
    expect(document.activeElement).toBe(trigger);
  } finally {
    window.removeEventListener('keydown', outerKey);
    view.unmount();
    restore();
  }
});

test('HoldRegion reopens one list where it was left and starts another at its top', () => {
  const list = (listKey: string) => (
    <HoldRegion listKey={listKey} live="paused" onHold={() => {}}>
      rows
    </HoldRegion>
  );
  const region = (view: ReturnType<typeof render>) => view.container.firstElementChild as HTMLElement;
  const first = render(list('traces'));
  act(() => {
    region(first).scrollTop = 240;
    region(first).dispatchEvent(new Event('scroll'));
  });
  first.unmount();

  const back = render(list('traces'));
  try {
    expect(region(back).scrollTop).toBe(240);
    back.rerender(list('logs'));
    expect(region(back).scrollTop).toBe(0);
  } finally {
    back.unmount();
    sessionStorage.clear();
  }
});

test('CodeBlock colors JSON by role, keeps its text exact and marks a quote that crosses tokens', () => {
  const code = JSON.stringify({ name: '<b>x</b>', count: 2, ok: true, list: [1] }, null, 2);
  const quote = '"count": 2';
  const view = render(<CodeBlock code={code} language="json" quotes={[quote]} copyable />);
  try {
    const pre = view.container.querySelector('pre') as HTMLPreElement;
    expect(pre.textContent).toBe(code);
    expect(pre.querySelector('b')).toBeNull();
    expect([...pre.querySelectorAll('mark')].map((mark) => mark.textContent).join('')).toBe(quote);

    const runs = [...pre.querySelectorAll('span > span, span > mark')];
    const ink = (text: string) => runs.find((run) => run.textContent?.includes(text))?.className;
    expect(ink('name')).toContain('--code-keyword');
    expect(ink('<b>')).toContain('--code-string');
    expect(ink('2')).toContain('--code-number');
    expect(ink('true')).toContain('--code-number');
    for (const punctuation of ['{', ':', ',', '[', ']', '}']) {
      expect(ink(punctuation), punctuation).toContain('--code-muted');
    }
    expect(view.container.querySelector('button')?.textContent).toBe('Copy');
  } finally {
    view.unmount();
  }
});

test('keying QueryClientProvider by SessionController version rebinds observers to the new client', () => {
  const controller = new SessionController();
  controller.queryClient.setQueryData(['sample'], 'old-value');

  function Probe() {
    const query = useQuery({
      queryKey: ['sample'],
      queryFn: () => 'new-value',
      staleTime: Number.POSITIVE_INFINITY,
    });
    return <span data-value>{query.data ?? 'empty'}</span>;
  }

  const view = render(
    <QueryClientProvider key={controller.version} client={controller.queryClient}>
      <Probe />
    </QueryClientProvider>,
  );
  try {
    expect(view.container.querySelector('[data-value]')?.textContent).toBe('old-value');

    controller.resetForIdentityChange({ tenant: 'acme', event: 'switch', broadcast: false });
    controller.queryClient.setQueryData(['sample'], 'fresh-value');
    view.rerender(
      <QueryClientProvider key={controller.version} client={controller.queryClient}>
        <Probe />
      </QueryClientProvider>,
    );
    expect(view.container.querySelector('[data-value]')?.textContent).toBe('fresh-value');
  } finally {
    view.unmount();
    controller.dispose();
  }
});

test('AccountPage 403 refusal on a populated credentials query evicts ONLY that normalized cache entry while preserving profile and session', async () => {
  const controller = new SessionController();
  const tenant = 'acme';
  const principalId = 'user-1';
  let refuseCredentials = false;
  let credentialRefusals = 0;
  const fetchMock = vi.fn<typeof fetch>(async (input) => {
    const url = String(input);
    const jsonRes = (body: unknown, status = 200) =>
      new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });
    if (url.includes(`/auth/browser/session?tenant=${tenant}`)) {
      return jsonRes({
        sessions: [
          {
            tenant,
            tenant_id: 't1',
            tenant_name: 'Acme',
            principal_id: principalId,
            principal_kind: 'user',
            username: 'alice',
            credential: 'password',
            permissions: ['cards:read'],
            expires_at: '2027-01-01T00:00:00Z',
          },
        ],
      });
    }
    if (url === '/auth/browser/session') {
      return jsonRes({
        sessions: [
          {
            tenant,
            tenant_id: 't1',
            tenant_name: 'Acme',
            principal_id: principalId,
            principal_kind: 'user',
            username: 'alice',
            credential: 'password',
            permissions: ['cards:read'],
            expires_at: '2027-01-01T00:00:00Z',
          },
        ],
      });
    }
    if (url.includes(`/auth/browser/methods?tenant=${tenant}`)) {
      return jsonRes({
        password: true,
        company_sso: false,
        providers: [],
        signup: false,
        local_signup: false,
        email_discovery: false,
        password_reset: false,
        email_verification_required: false,
        signup_providers: [],
      });
    }
    if (url.includes(`/v1/tenants/${tenant}/principals/me`)) {
      return jsonRes({
        tenant,
        tenant_id: 't1',
        principal_id: principalId,
        principal_kind: 'user',
        username: 'alice',
        display_name: 'Alice',
        email: 'alice@wyrd.test',
        authentication: 'password',
        permissions: ['cards:read'],
      });
    }
    if (url.includes(`/v1/tenants/${tenant}/principals/${principalId}/credentials`)) {
      if (refuseCredentials) {
        credentialRefusals += 1;
        return jsonRes(
          {
            code: 'WYRD_PERMISSION_403_DENIED_RBAC',
            title: 'Permission denied (RBAC)',
            status: 403,
            remediation: 'Ask an admin.',
          },
          403,
        );
      }
      return jsonRes({
        credentials: [
          {
            id: 'cred-1',
            name: 'existing-populated-key',
            prefix: 'wyrd_sk_existing',
            permission_ceiling: ['cards:read'],
            created_at: '2026-12-01T00:00:00Z',
            expires_at: '2027-01-01T00:00:00Z',
            revoked_at: null,
            last_used_at: null,
          },
        ],
        next_cursor: null,
      });
    }
    return jsonRes({ status: 404, title: 'Not found' }, 404);
  });
  vi.stubGlobal('fetch', fetchMock);
  const history = createMemoryHistory({ initialEntries: [`/t/${tenant}/settings/account`] });
  const router = createSpaRouter(controller);
  router.update({ history, context: router.options.context });
  const view = render(
    <QueryClientProvider client={controller.queryClient}>
      <RouterProvider router={router} />
    </QueryClientProvider>,
  );
  const credKey = credentialsQueryOptions(tenant, principalId, null).queryKey;
  const profileKey = profileQueryOptions(tenant, principalId).queryKey;
  const sessionKey = queryKeys.session(tenant);

  try {
    await vi.waitFor(() => {
      expect(view.container.textContent).toContain('existing-populated-key');
      expect(controller.queryClient.getQueryData(credKey)).toBeDefined();
      expect(controller.queryClient.getQueryData(profileKey)).toBeDefined();
      expect(controller.queryClient.getQueryData(sessionKey)).toBeDefined();
    });
    const priorProfile = controller.queryClient.getQueryData(profileKey);
    const priorSession = controller.queryClient.getQueryData(sessionKey);

    // Refuse the SAME normalized page-1 credentials key via refetch (NOT invalidateQueries) so only
    // AccountPage's refusal consumer (`controller.evictQuery`) can remove the cached entry.
    refuseCredentials = true;
    await act(async () => {
      await controller.queryClient.refetchQueries({ queryKey: credKey, exact: true });
    });

    await vi.waitFor(() => {
      expect(controller.queryClient.getQueryCache().find({ queryKey: credKey })).toBeUndefined();
    });
    expect(credentialRefusals).toBe(1);
    expect(controller.queryClient.getQueryData(credKey)).toBeUndefined();
    // Independent profile and session cache entries survive with identical object references.
    expect(controller.queryClient.getQueryData(profileKey)).toBe(priorProfile);
    expect(controller.queryClient.getQueryData(sessionKey)).toBe(priorSession);
    expect(controller.queryClient.getQueryData(profileKey)).toMatchObject({ username: 'alice' });
    expect(controller.queryClient.getQueryData(sessionKey)).toMatchObject({ tenant, principal_id: principalId });
  } finally {
    view.unmount();
    controller.dispose();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  }
});

test('incoming same-viewer login notification hides active workspace and replaces QueryClient', () => {
  const controller = new SessionController();
  try {
    controller.bindIdentity('acme', 'user-1');
    const oldClient = controller.queryClient;
    const key = queryKeys.credentials('acme', 'user-1', null);
    oldClient.setQueryData(key, {
      credentials: [{ id: 'old' }],
      next_cursor: null,
    });

    window.dispatchEvent(
      new StorageEvent('storage', {
        key: 'wyrd-session-event',
        newValue: JSON.stringify({
          tenant: 'acme',
          event: 'login',
          nonce: 'same-viewer-login',
        }),
      }),
    );

    expect(controller.hidden).toBe(true);
    expect(controller.queryClient).not.toBe(oldClient);
    expect(oldClient.getQueryData(key)).toBeUndefined();
    expect(controller.queryClient.getQueryData(key)).toBeUndefined();
  } finally {
    controller.dispose();
  }
});
