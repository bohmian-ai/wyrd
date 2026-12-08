import { expect, test } from 'vitest';
import { readingOrder } from './layout.js';

test('saved positions authored out of order stack top to bottom, then left to right', () => {
  const placed = [
    { x: 6, y: 4, w: 6, h: 4 },
    { x: 0, y: 0, w: 12, h: 4 },
    { x: 0, y: 4, w: 6, h: 4 }
  ];
  expect(readingOrder(placed)).toEqual([1, 2, 0]);
});
