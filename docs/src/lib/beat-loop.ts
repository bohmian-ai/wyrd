import { useCallback, useEffect, useState } from 'react';

export type BeatLoop = {
  /** The current beat, an index into the durations. */
  beat: number;
  playing: boolean;
  /** Playing and onscreen in a visible tab. */
  running: boolean;
  /** Whether the beat is in `spec`, a beat such as `3` or an inclusive range such as `1-4`. */
  at: (spec: string) => boolean;
  /** Pause or resume; from the finished state, play again from the first beat. */
  toggle: () => void;
  /** Play from the first beat. */
  replay: () => void;
  /** Ref callback for the figure's root element; starts the loop and tracks its visibility. */
  ref: (node: Element | null) => (() => void) | undefined;
};

/**
 * The clock behind the landing page's illustrative figures. A figure is a
 * series of beats with the given durations; the last beat is its finished
 * state, which the server renders, so the figure's meaning never depends on
 * JavaScript. The pace is illustrative, not measured performance.
 *
 * Once attached through `ref`, the loop plays unless the reader prefers
 * reduced motion, and it stops while the figure is offscreen or the tab is
 * hidden. `durations` must be a stable array, declared outside the component.
 */
export function useBeatLoop(durations: readonly number[]): BeatLoop {
  const last = durations.length - 1;
  const [beat, setBeat] = useState(last);
  const [playing, setPlaying] = useState(false);
  const [visible, setVisible] = useState(true);
  const running = playing && visible;

  // Advance one beat after the current beat's duration.
  useEffect(() => {
    if (!running) return;
    const timer = setTimeout(() => setBeat((b) => (b + 1) % durations.length), durations[beat]);
    return () => clearTimeout(timer);
  }, [running, beat, durations]);

  // Start playing unless motion is reduced, and track the node's visibility.
  const ref = useCallback((node: Element | null) => {
    if (!node) return undefined;
    if (!matchMedia('(prefers-reduced-motion: reduce)').matches) {
      setBeat(0);
      setPlaying(true);
    }
    let onscreen = true;
    const update = () => setVisible(onscreen && !document.hidden);
    const observer = new IntersectionObserver(([entry]) => {
      onscreen = entry.isIntersecting;
      update();
    });
    observer.observe(node);
    document.addEventListener('visibilitychange', update);
    return () => {
      observer.disconnect();
      document.removeEventListener('visibilitychange', update);
    };
  }, []);

  const at = (spec: string): boolean => {
    const [from, to = from] = spec.split('-').map(Number);
    return beat >= from && beat <= to;
  };

  const toggle = (): void => {
    if (!playing && beat === last) setBeat(0);
    setPlaying(!playing);
  };

  const replay = (): void => {
    setBeat(0);
    setPlaying(true);
  };

  return { beat, playing, running, at, toggle, replay, ref };
}
