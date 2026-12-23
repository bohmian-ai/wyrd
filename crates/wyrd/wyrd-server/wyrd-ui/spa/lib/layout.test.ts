// @vitest-environment node
import { expect, test } from 'vitest';
import { edit, place, readingOrder } from './layout';

test('saved positions authored out of order stack top to bottom, then left to right', () => {
  const placed = [
    { x: 6, y: 4, w: 6, h: 4 },
    { x: 0, y: 0, w: 12, h: 4 },
    { x: 0, y: 4, w: 6, h: 4 },
  ];
  expect(readingOrder(placed)).toEqual([1, 2, 0]);
});

test('an edit of a placed panel yields only the saved layout fields', () => {
  const [placed] = place([{ x: 0, y: 6, w: 12, h: 6 }]);
  expect(edit(placed, 0, 1, true)).toEqual({ x: 0, y: 6, w: 12, h: 7 });
  expect(edit(placed, 0, 1, false)).toEqual({ x: 0, y: 7, w: 12, h: 6 });
});
