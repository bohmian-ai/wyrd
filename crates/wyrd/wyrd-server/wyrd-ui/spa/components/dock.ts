/** Where a record inspector docks, remembered in this browser and shared by Logs, Trace detail and Browser RUM. */
import { useState } from 'react';

export type Dock = 'right' | 'bottom';

const DOCK_STORAGE_KEY = 'wyrd-inspector-dock';

function readDock(): Dock {
  try {
    return localStorage.getItem(DOCK_STORAGE_KEY) === 'bottom' ? 'bottom' : 'right';
  } catch {
    return 'right';
  }
}

/** The remembered dock side and a way to flip it. */
export function useDock(): readonly [Dock, () => void] {
  const [dock, setDock] = useState(readDock);
  function flip() {
    const next = dock === 'right' ? 'bottom' : 'right';
    setDock(next);
    try {
      localStorage.setItem(DOCK_STORAGE_KEY, next);
    } catch {
      // Ignore storage errors in restricted contexts.
    }
  }
  return [dock, flip];
}
