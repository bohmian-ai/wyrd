import { expect, test } from 'vitest';
import type { Operation, PermissionCatalogEntry, PermissionScopeKind, RoleView } from '@spa/generated/contracts';
import { assignmentOf, blankScope, draftedScope, previewGrant, type ScopeDraft } from './access';

const entry = (name: string, ...scopes: PermissionScopeKind[]): PermissionCatalogEntry => {
  const [resource, action] = name.split(':') as [never, never];
  return { resource, action, label: name, description: name, compatible_scopes: ['all', ...scopes], custom_role_eligible: true };
};
const catalog = [
  entry('cards:read', 'card'),
  entry('verifier:run', 'verifier_card'),
  entry('services:install', 'service_card'),
  entry('gateway:invoke', 'gateway'),
  entry('destinations:invoke', 'destination'),
  entry('connections:use', 'connection'),
  entry('audit:read'),
];
const role = (...names: string[]): RoleView => ({
  id: 'r',
  name: 'mixed',
  builtin: false,
  description: null,
  member_count: 0,
  operations: names.map((name) => {
    const [resource, action] = name.split(':');
    return { resource, action } as Operation;
  }),
});
const everything = role(...catalog.map((one) => `${String(one.resource)}:${String(one.action)}`));
const granted = (scope: ScopeDraft, held = everything) => previewGrant(held, scope, catalog).granted.map((one) => one.name);

test('a role contributes only the operations its scope is compatible with', () => {
  expect(granted(blankScope('all'))).toHaveLength(catalog.length);
  expect(granted(blankScope('card_family', 'Agent'))).toEqual(['cards:read']);
  expect(granted(blankScope('card_family', 'Verifier'))).toEqual(['cards:read', 'verifier:run']);
  expect(granted(blankScope('card_version', 'Service'))).toEqual(['cards:read', 'services:install']);
  expect(granted(blankScope('gateway_model'))).toEqual(['gateway:invoke']);
  expect(granted(blankScope('destination'))).toEqual(['destinations:invoke']);
  expect(granted(blankScope('connection'))).toEqual(['connections:use']);
  const { excluded } = previewGrant(everything, blankScope('destination'), catalog);
  expect(excluded.find((one) => one.name === 'verifier:run')?.reason).toBe('Applies only to the whole workspace or a Verifier Card.');
});

test('workspace administration applies to the whole workspace only', () => {
  const admin = role('wildcard:wildcard');
  expect(granted(blankScope('all'), admin)).toEqual(['*']);
  expect(granted(blankScope('card_family'), admin)).toEqual([]);
});

test('no assignment is offered until its target is named and something applies', () => {
  const family = blankScope('card_family', 'Repository');
  const named = { ...family, text: { name: ' support-api ' } };
  const at = (held: RoleView, draft: ScopeDraft) => assignmentOf(held, draft, previewGrant(held, draft, catalog));
  expect(draftedScope(family)).toBeNull();
  expect(at(everything, family)).toBeNull();
  expect(at(everything, named)).toEqual({ role: 'mixed', scope: { card: { family: { kind: 'Repository', name: 'support-api' } } } });
  expect(at(role('audit:read'), named)).toBeNull();
});
