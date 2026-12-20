// @vitest-environment jsdom
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { expect, test, vi } from 'vitest';
import { QueryClientProvider, useQuery } from '@tanstack/react-query';
import { createMemoryHistory, RouterProvider } from '@tanstack/react-router';
import { PasswordInput } from '~/components/settings/controls';
import { Field, Input } from '~/components/ui/core';
import { credentialsQueryOptions, profileQueryOptions, queryKeys } from './lib/queries';
import { SessionController } from './lib/session';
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
            display_name: 'Alice',
            email: 'alice@wyrd.test',
            authentication: 'password',
            credential: null,
            permissions: ['cards:read'],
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
            display_name: 'Alice',
            email: 'alice@wyrd.test',
            authentication: 'password',
            credential: null,
            permissions: ['cards:read'],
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
  router.update({ history });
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
