// @vitest-environment node
import { expect, test } from 'vitest';
import { cardLabel, parameterText, parameterType } from './experiment';

test('parameters format their recorded type and value including false, zero, JSON, and absent', () => {
  expect(parameterType({ type: 'float', value: 0.1 })).toBe('float');
  expect(parameterType(undefined)).toBe('not recorded');
  expect(parameterText({ type: 'json', value: { layers: [64, 32] } })).toBe('{"layers":[64,32]}');
  expect(parameterText({ type: 'bool', value: false })).toBe('false');
  expect(parameterText({ type: 'int', value: 0 })).toBe('0');
  expect(parameterText({ type: 'str', value: 'adamw' })).toBe('adamw');
  expect(parameterText(undefined)).toBe('not recorded');
});

test('cardLabel formats an exact Card reference as name@version', () => {
  expect(cardLabel({ name: 'churn-model', version: '1.2.0' })).toBe('churn-model@1.2.0');
});
