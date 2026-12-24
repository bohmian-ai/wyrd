/** The one-pixel divider between a work area and its docked inspector, dragged or moved with the arrow keys. */
import type { KeyboardEvent, PointerEvent, RefObject } from 'react';
import type { Dock } from '@spa/components/dock';
import { cn } from '@spa/components/ui/core';

export function DockSplitter({
  dock,
  label,
  work,
  share,
  min,
  max,
  onResize,
  className,
}: {
  readonly dock: Dock;
  readonly label: string;
  /** The element holding both sides; shares are percentages of it. */
  readonly work: RefObject<HTMLElement | null>;
  /** Percent of the work area the inspector takes. */
  readonly share: number;
  readonly min: number;
  readonly max: number;
  readonly onResize: (share: number) => void;
  readonly className?: string;
}) {
  const resize = (next: number) => onResize(Math.max(min, Math.min(max, next)));

  function resizeByPointer(event: PointerEvent) {
    const box = work.current?.getBoundingClientRect();
    if (!box || !event.currentTarget.hasPointerCapture(event.pointerId)) return;
    resize(
      100 *
        (dock === 'right' ? (box.right - event.clientX) / box.width : (box.bottom - event.clientY) / box.height),
    );
  }

  function resizeByKey(event: KeyboardEvent) {
    const step = { ArrowLeft: 3, ArrowUp: 3, ArrowRight: -3, ArrowDown: -3 }[event.key];
    if (step === undefined) return;
    event.preventDefault();
    resize(share + step);
  }

  return (
    <div
      role="separator"
      tabIndex={0}
      aria-label={label}
      aria-orientation={dock === 'right' ? 'vertical' : 'horizontal'}
      aria-valuemin={min}
      aria-valuemax={max}
      aria-valuenow={Math.round(share)}
      onPointerDown={(event) => event.currentTarget.setPointerCapture(event.pointerId)}
      onPointerMove={resizeByPointer}
      onKeyDown={resizeByKey}
      className={cn(
        'relative z-[2] shrink-0 touch-none bg-[var(--border)] select-none after:absolute hover:bg-[var(--declare)] focus-visible:bg-[var(--declare)] focus-visible:outline-none',
        dock === 'right'
          ? 'w-px cursor-col-resize after:-inset-x-1 after:inset-y-0'
          : 'h-px cursor-row-resize after:inset-x-0 after:-inset-y-1',
        className,
      )}
    />
  );
}
