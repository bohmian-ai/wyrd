// @vitest-environment node
import { expect, test } from 'vitest';
import type { CardTypes } from 'wyrd-ai';
import type {
  CredentialListResponse,
  CredentialMetadata,
  CurrentUserProfile,
  IssuedCredential,
} from './browser-contracts';
import {
  credentialsPath,
  isValidKeyLifetimeDays,
  keyLifetimeSeconds,
  keyState,
  MAX_KEY_LIFETIME_DAYS,
} from './account';
import { fallbackProblem, problemGuidance } from './problems';
import { safeNextPath } from './tenant-navigation';
import { isValidTenantKey, tenantKeyOf } from 'wyrd-ai-ui/tenant';

type AssertAssignable<To, From extends To> = From;

test('browser-contracts matches generated wyrd-ai Account wire types', () => {
  type _c1 = AssertAssignable<CredentialMetadata, CardTypes.CredentialMetadata>;
  type _c2 = AssertAssignable<CardTypes.CredentialMetadata, CredentialMetadata>;
  type _l1 = AssertAssignable<CredentialListResponse, CardTypes.CredentialListResponse>;
  type _l2 = AssertAssignable<CardTypes.CredentialListResponse, CredentialListResponse>;
  type _p1 = AssertAssignable<CurrentUserProfile, CardTypes.CurrentUserProfile>;
  type _p2 = AssertAssignable<CardTypes.CurrentUserProfile, CurrentUserProfile>;
  type _i1 = AssertAssignable<IssuedCredential, CardTypes.IssuedCredential>;
  type _i2 = AssertAssignable<CardTypes.IssuedCredential, IssuedCredential>;
  type _checks = [_c1, _c2, _l1, _l2, _p1, _p2, _i1, _i2];
  const sample: _checks | null = null;
  expect(sample).toBeNull();
});

test('shared problems owner uses canonical catalog codes and preserves seconds under one minute', () => {
  expect(fallbackProblem(403).code).toBe('WYRD_PERMISSION_403_DENIED_RBAC');
  expect(fallbackProblem(503).code).toBe('WYRD_SPEC_502_UPSTREAM_FAILURE');
  expect(fallbackProblem(503).status).toBe(503);
  expect(problemGuidance({ title: 'Rate limited', details: { retry_after_seconds: 12 } })).toBe('Try again in 12 seconds.');
  expect(problemGuidance({ title: 'Rate limited', details: { retry_after_seconds: 90 } })).toBe('Try again in 2 minutes.');
  expect(problemGuidance({ title: 'Rate limited', details: { retry_after_seconds: 60 } })).toBe('Try again in 1 minute.');
});

test('shared tenant key grammar accepts and rejects Rust TenantSlug cases', () => {
  for (const valid of ['a', 'acme', 'team_1-a', 'a'.repeat(63)]) {
    expect(isValidTenantKey(valid), valid).toBe(true);
  }
  for (const invalid of ['', 'Acme', '-acme', '_acme', 'acme!', 'a'.repeat(64), 'a/b', 'a b']) {
    expect(isValidTenantKey(invalid), invalid).toBe(false);
  }
  expect(tenantKeyOf('https://wyrd.example/t/acme/settings/account')).toBe('acme');
  expect(tenantKeyOf('/t/team_1-a?x=1')).toBe('team_1-a');
  expect(tenantKeyOf('/t/BAD')).toBeNull();
});

test('shared safeNextPath accepts exact tenant root and nested paths on same origin only', () => {
  expect(safeNextPath('/t/acme', 'acme', 'https://wyrd.example/t/acme/login')).toBe('/t/acme');
  expect(safeNextPath('/t/acme?tab=1#top', 'acme', 'https://wyrd.example/t/acme/login')).toBe('/t/acme?tab=1#top');
  expect(safeNextPath('/t/acme/settings/account?after=c1', 'acme', 'https://wyrd.example/t/acme/login')).toBe(
    '/t/acme/settings/account?after=c1',
  );
  expect(safeNextPath('/t/acme2/settings', 'acme', 'https://wyrd.example/t/acme/login')).toBeNull();
  expect(safeNextPath('https://evil.test/t/acme', 'acme', 'https://wyrd.example/t/acme/login')).toBeNull();
  expect(safeNextPath('//evil.test/t/acme', 'acme', 'https://wyrd.example/t/acme/login')).toBeNull();
});

test('shared account helpers enforce bounds, cursor encoding, and lifecycle states', () => {
  expect(isValidKeyLifetimeDays(1)).toBe(true);
  expect(isValidKeyLifetimeDays(MAX_KEY_LIFETIME_DAYS)).toBe(true);
  expect(isValidKeyLifetimeDays(0)).toBe(false);
  expect(isValidKeyLifetimeDays(MAX_KEY_LIFETIME_DAYS + 1)).toBe(false);
  expect(isValidKeyLifetimeDays(1.5)).toBe(false);
  expect(keyLifetimeSeconds(30)).toBe(2_592_000);
  expect(credentialsPath('user/1', null)).toBe('/principals/user%2F1/credentials?limit=50');
  expect(credentialsPath('user/1', 'a+b')).toBe('/principals/user%2F1/credentials?limit=50&cursor=a%2Bb');
  expect(keyState({ revoked_at: '2026-01-01T00:00:00Z', expires_at: null }, Date.parse('2026-01-02T00:00:00Z'))).toBe('revoked');
  expect(keyState({ revoked_at: null, expires_at: '2026-01-01T00:00:00Z' }, Date.parse('2026-01-02T00:00:00Z'))).toBe('expired');
  expect(keyState({ revoked_at: null, expires_at: '2026-01-03T00:00:00Z' }, Date.parse('2026-01-02T00:00:00Z'))).toBe('active');
});
