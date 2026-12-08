/**
 * Editing a view grid by pointer and keyboard, shared by every grid that
 * edits panel layouts. An edit is previewed as a draft and reported only when
 * completed; cancelling reports nothing.
 */
import { useEffect, useRef, useState, type KeyboardEvent as ReactKeyboardEvent, type PointerEvent as ReactPointerEvent } from 'react';
import { COLUMNS, GAP, ROW, edit } from './layout.js';
import type { Layout } from './schemas.js';

const KEYS: Record<string, [number, number]> = { ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1] };

/** The edit in progress: one panel's previewed layout. */
export type LayoutDraft = { readonly id: string; readonly layout: Layout };

/**
 * One grid's layout editing. `from(id)` is the layout an edit of `id` starts
 * from, `width` the grid's rendered width in px, and `onCommit` receives each
 * completed edit. Arrows move and Shift+arrows resize the draft by whole
 * cells; Enter or leaving the handle completes it and Escape cancels it. A
 * pointer drag on the handle moves and on the corner resizes; release
 * completes it, and pointercancel or Escape anywhere ends it with nothing
 * reported. Unmounting ends a held gesture.
 */
export function useLayoutEdit(from: (id: string) => Layout, width: number, onCommit: (id: string, layout: Layout) => void) {
  const [draft, setDraftState] = useState<LayoutDraft>();
  const draftNow = useRef<LayoutDraft | undefined>(undefined);
  const setDraft = (next: LayoutDraft | undefined) => {
    draftNow.current = next;
    setDraftState(next);
  };
  /** Ends the held pointer gesture, if any, without completing it. */
  const release = useRef<(() => void) | undefined>(undefined);
  const latest = useRef({ from, width, onCommit });
  latest.current = { from, width, onCommit };
  useEffect(() => () => release.current?.(), []);

  /** The layout an edit of `id` continues from: its draft, else where it is. */
  const current = (id: string) => (draftNow.current?.id === id ? draftNow.current.layout : latest.current.from(id));

  /** Ends any held gesture and reports the draft, if there is one. */
  function commit() {
    release.current?.();
    const held = draftNow.current;
    if (!held) return;
    setDraft(undefined);
    latest.current.onCommit(held.id, held.layout);
  }

  /** Drops the edit in progress, ending a held pointer gesture so it cannot complete later. */
  function cancel() {
    release.current?.();
    if (draftNow.current) setDraft(undefined);
  }

  function key(id: string, event: ReactKeyboardEvent) {
    const step = KEYS[event.key];
    if (step) {
      event.preventDefault();
      setDraft({ id, layout: edit(current(id), step[0], step[1], event.shiftKey) });
    } else if (event.key === 'Enter') {
      event.preventDefault();
      commit();
    } else if (event.key === 'Escape') {
      cancel();
    }
  }

  function drag(id: string, resize: boolean, event: ReactPointerEvent<HTMLElement>) {
    if (event.button !== 0) return;
    event.preventDefault();
    cancel();
    const target = event.currentTarget;
    const start = current(id);
    const column = (latest.current.width + GAP) / COLUMNS;
    const [pointer, startX, startY] = [event.pointerId, event.clientX, event.clientY];
    target.setPointerCapture(pointer);
    const move = (next: PointerEvent) =>
      setDraft({ id, layout: edit(start, Math.round((next.clientX - startX) / column), Math.round((next.clientY - startY) / (ROW + GAP)), resize) });
    const escape = (next: KeyboardEvent) => {
      if (next.key === 'Escape') cancel();
    };
    const stop = () => {
      release.current = undefined;
      target.removeEventListener('pointermove', move);
      target.removeEventListener('pointerup', end);
      target.removeEventListener('pointercancel', end);
      window.removeEventListener('keydown', escape);
      if (target.hasPointerCapture?.(pointer)) target.releasePointerCapture(pointer);
    };
    const end = (last: PointerEvent) => {
      stop();
      if (last.type === 'pointerup') commit();
      else setDraft(undefined);
    };
    release.current = stop;
    target.addEventListener('pointermove', move);
    target.addEventListener('pointerup', end);
    target.addEventListener('pointercancel', end);
    window.addEventListener('keydown', escape);
  }

  return { draft, draftNow, key, drag, commit, cancel };
}
