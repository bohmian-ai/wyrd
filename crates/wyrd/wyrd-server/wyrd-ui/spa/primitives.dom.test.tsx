// @vitest-environment jsdom
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { expect, test } from 'vitest';
import { QueryClientProvider, useQuery } from '@tanstack/react-query';
import { PasswordInput } from '~/components/settings/controls';
import { Field, Input } from '~/components/ui/core';
import { SessionController } from './lib/session';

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
