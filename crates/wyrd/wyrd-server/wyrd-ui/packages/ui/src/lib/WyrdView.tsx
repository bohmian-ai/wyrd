/**
 * Renders one view document. The document is validated once; each panel is
 * validated and loaded on its own, so an invalid or failing panel never blocks
 * its siblings. A new document or a brushed range aborts every in-flight load
 * and only the current generation may write results.
 */
import {
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ComponentType,
  type CSSProperties,
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
  type RefObject
} from 'react';
import { fmtInstant, parseInstant } from './format.js';
import { failed, wyrdProblem, type ActionIntent, type ActionState, type Problem } from './contract.js';
import {
  inputProblem,
  loadPanel,
  resolveRange,
  validateIntent,
  validatePanel,
  type ComponentName,
  type ComponentProps,
  type ValidPanel
} from './loaders.js';
import { ViewDocumentSchema, type AbsoluteRange, type Layout, type Range } from './schemas.js';
import { COLUMNS, GAP, NARROW, ROW, edit, place, rowsHeight, type Placement } from './layout.js';
import ActionButton from './components/ActionButton.js';
import CardHeader from './components/CardHeader.js';
import CardInventory from './components/CardInventory.js';
import CardFacts from './components/CardFacts.js';
import RelationshipList from './components/RelationshipList.js';
import ArtifactTable from './components/ArtifactTable.js';
import PromptMessages from './components/PromptMessages.js';
import PromptVariables from './components/PromptVariables.js';
import UsedBy from './components/UsedBy.js';
import VerifierDefinition from './components/VerifierDefinition.js';
import RunsOn from './components/RunsOn.js';
import RepositoryIndex from './components/RepositoryIndex.js';
import RepositoryPolicy from './components/RepositoryPolicy.js';
import ReviewSets from './components/ReviewSets.js';
import RepositoryDeclare from './components/RepositoryDeclare.js';
import GithubIntegration from './components/GithubIntegration.js';
import VerificationExecution from './components/VerificationExecution.js';
import VersionDiff from './components/VersionDiff.js';
import Chart from './components/Chart.js';
import EmptyState from './components/EmptyState.js';
import FacetRail from './components/FacetRail.js';
import RecordDetail from './components/RecordDetail.js';
import RecordTable from './components/RecordTable.js';
import StatStrip from './components/StatStrip.js';
import TraceWaterfall from './components/TraceWaterfall.js';
import type { PanelLoader, WyrdViewProps } from './view.js';
import './WyrdView.css';

/** One rendered panel. */
interface PanelView {
  id: string;
  component: ComponentName;
  props?: ComponentProps[ComponentName];
  problem?: Problem;
  actions: Record<string, ActionState>;
}

/** The component that renders each catalog name; each takes its own catalog props. */
const VIEWS: Record<ComponentName, ComponentType<any>> = {
  Chart,
  CardHeader,
  CardInventory,
  CardFacts,
  RelationshipList,
  ArtifactTable,
  PromptMessages,
  PromptVariables,
  UsedBy,
  VersionDiff,
  VerifierDefinition,
  RunsOn,
  RepositoryIndex,
  RepositoryPolicy,
  ReviewSets,
  RepositoryDeclare,
  GithubIntegration,
  VerificationExecution,
  StatStrip,
  FacetRail,
  RecordTable,
  TraceWaterfall,
  RecordDetail
};
/** How often a live panel re-reads. */
const LIVE_MS = 5_000;

const KEYS: Record<string, [number, number]> = { ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1] };

/**
 * State that load callbacks and pointer gestures read after the render that
 * started them: `ref` always holds the value last written, before React
 * re-renders with it.
 */
function useLive<T>(initial: T): [T, RefObject<T>, (next: T) => void] {
  const [value, setValue] = useState(initial);
  const ref = useRef(initial);
  const write = useRef((next: T) => {
    ref.current = next;
    setValue(next);
  }).current;
  return [value, ref, write];
}

export default function WyrdView({ doc, executor, load, onaction, mode, onlayout }: WyrdViewProps) {
  const parsed = useMemo(() => ViewDocumentSchema.safeParse(doc), [doc]);
  const [brushed, setBrushed] = useState<AbsoluteRange | undefined>();
  const [panels, panelsNow, setPanels] = useLive<PanelView[]>([]);
  const controllers = useRef<AbortController[]>([]);
  const timers = useRef<ReturnType<typeof setInterval>[]>([]);
  /** The in-flight refresh of each live panel. */
  const refreshing = useRef(new Map<string, AbortController>());
  /** Counts panel generations, so a host action that outlives its panels writes nothing. */
  const generation = useRef(0);

  /** The host's loader or executor; memoized so a host re-passing the same one never reloads panels. */
  const source = load ?? executor;
  const loader = useMemo<PanelLoader>(() => {
    if (typeof source === 'function') return source;
    return (component, input, context) =>
      source
        ? loadPanel(component, input, { executor: source, ...context })
        : Promise.resolve(wyrdProblem('internal', 'This host passed no executor or loader, so it cannot load panels.'));
  }, [source]);

  /** What panels load from: the range and panels without their layout, so a layout-only change never reloads. */
  const content = useMemo(
    () => (parsed.success ? JSON.stringify([parsed.data.range, parsed.data.panels.map(({ layout: _, ...panel }) => panel)]) : undefined),
    [parsed]
  );

  // A changed document drops any brushed range, before the load below starts.
  const [loaded, setLoaded] = useState(content);
  if (loaded !== content) {
    setLoaded(content);
    setBrushed(undefined);
  }

  useEffect(() => {
    start(brushed, loader);
    return abortAll;
    // `parsed` is read through `content`: a layout-only change must not reload.
  }, [content, brushed, loader]);

  /** Rendered width; zero until measured. */
  const [width, setWidth] = useState(0);
  const root = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const element = root.current;
    if (!element) return;
    setWidth(element.clientWidth);
    const observer = new ResizeObserver(() => setWidth(element.clientWidth));
    observer.observe(element);
    return () => observer.disconnect();
  }, []);
  const narrow = width > 0 && width < NARROW;
  const editable = !!onlayout && !narrow;

  /** Completed edits, shown and reported until the host passes a new document. */
  const [kept, keptNow, setKept] = useLive<Record<string, Layout>>({});
  /** The edit in progress, previewed but not yet reported. */
  const [draft, draftNow, setDraft] = useLive<{ id: string; layout: Layout } | undefined>(undefined);
  /** Ends the held pointer gesture, if any, without completing it. */
  const release = useRef<(() => void) | undefined>(undefined);

  /** Its authored values, layout included; re-parsing or re-rendering unchanged values keeps local edits. */
  const authored = useMemo(() => (parsed.success ? JSON.stringify(parsed.data) : undefined), [parsed]);
  // A new document, or new authored values in the same one, drops local edits; leaving ends a held gesture.
  useLayoutEffect(() => {
    cancel();
    if (Object.keys(keptNow.current).length > 0) setKept({});
  }, [doc, authored]);
  useEffect(() => () => release.current?.(), []);
  // Narrowing or a host dropping its handler ends editing: the preview goes before its controls do.
  useLayoutEffect(() => {
    if (!editable) cancel();
  }, [editable]);

  /**
   * Rendered panel heights in px; an unplaced panel occupies the rows its content needs.
   * Own entries only, replaced whole: any id, `__proto__` included, is a plain key.
   */
  const [heights, setHeights] = useState<Record<string, number>>({});
  const placements = useMemo(() => {
    if (!parsed.success) return new Map<string, Placement>();
    const layouts = parsed.data.panels.map((panel) =>
      draft?.id === panel.id ? draft.layout : Object.hasOwn(kept, panel.id) ? kept[panel.id] : panel.layout
    );
    const measured = parsed.data.panels.map((panel) => (Object.hasOwn(heights, panel.id) ? heights[panel.id] : 0));
    return new Map(place(layouts, measured).map((at, index): [string, Placement] => [parsed.data.panels[index].id, at]));
  }, [parsed, draft, kept, heights]);
  /**
   * Panels in reading order: document order on the grid, `(y, x)` when stacked.
   * Stacking keeps only panels of the current document: a replaced document's
   * panels stay loaded until the load effect starts the new ones.
   */
  const ordered = narrow
    ? panels
        .filter((each) => placements.has(each.id))
        .sort((a, b) => {
          const [p, q] = [placements.get(a.id)!, placements.get(b.id)!];
          return p.y - q.y || p.x - q.x;
        })
    : panels;

  const grid = useRef<HTMLDivElement>(null);
  const shown = JSON.stringify(ordered.map((each) => each.id));
  useLayoutEffect(() => {
    const element = grid.current;
    if (!element) return;
    const observer = new ResizeObserver((entries) =>
      setHeights((current) => {
        let next = current;
        for (const entry of entries) {
          const box = entry.target as HTMLElement;
          const id = box.dataset.panel;
          if (id === undefined) continue;
          if (!Object.hasOwn(next, id) || next[id] !== box.offsetHeight) next = { ...next, [id]: box.offsetHeight };
        }
        return next;
      })
    );
    for (const box of element.children) observer.observe(box);
    return () => observer.disconnect();
  }, [shown]);

  function boxStyle(id: string): CSSProperties | undefined {
    const at = placements.get(id);
    if (!at) return undefined;
    return {
      gridColumn: narrow ? '1 / -1' : `${at.x + 1} / span ${at.w}`,
      gridRow: narrow ? undefined : `${at.y + 1} / span ${at.h}`,
      // An unplaced panel keeps its content height inside the rows it occupies.
      ...(at.auto ? { alignSelf: 'start' } : { height: rowsHeight(at.h) })
    };
  }

  /** The layout an edit of `id` starts from; an unplaced panel starts from the rows its content occupies. */
  function current(id: string): Layout {
    const held = draftNow.current;
    if (held?.id === id) return held.layout;
    const { x, y, w, h } = placements.get(id)!;
    return { x, y, w, h: Math.min(48, h) };
  }

  /**
   * Ends any held pointer gesture, keeps the draft on screen and reports the
   * document with every completed edit, so a host that never passes it back
   * still holds all of them.
   * Collision and measured heights are rendering only and never reported.
   */
  function commit() {
    release.current?.();
    const held = draftNow.current;
    if (!held || !parsed.success) return;
    const done = { ...keptNow.current, [held.id]: held.layout };
    setDraft(undefined);
    setKept(done);
    onlayout?.({
      ...parsed.data,
      panels: parsed.data.panels.map((panel) => (Object.hasOwn(done, panel.id) ? { ...panel, layout: done[panel.id] } : panel))
    });
  }

  /** Drops the edit in progress, ending a held pointer gesture so it cannot complete later. */
  function cancel() {
    release.current?.();
    if (draftNow.current) setDraft(undefined);
  }

  /** Arrows move, Shift+arrows resize, Enter completes and Escape cancels the edit. */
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

  /**
   * A pointer drag: the handle moves, the corner resizes, both snapped to
   * whole cells. Release completes it; pointercancel or Escape anywhere ends
   * it with nothing reported, whatever has focus.
   */
  function drag(id: string, resize: boolean, event: ReactPointerEvent<HTMLElement>) {
    if (event.button !== 0) return;
    event.preventDefault();
    cancel();
    const target = event.currentTarget;
    const from = current(id);
    const column = (width + GAP) / COLUMNS;
    const [pointer, startX, startY] = [event.pointerId, event.clientX, event.clientY];
    target.setPointerCapture(pointer);
    const move = (next: PointerEvent) =>
      setDraft({ id, layout: edit(from, Math.round((next.clientX - startX) / column), Math.round((next.clientY - startY) / (ROW + GAP)), resize) });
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

  function abortAll() {
    for (const timer of timers.current) clearInterval(timer);
    timers.current = [];
    for (const controller of controllers.current) controller.abort();
    controllers.current = [];
  }

  function start(override: AbsoluteRange | undefined, run: PanelLoader) {
    abortAll();
    generation.current += 1;
    if (!parsed.success) {
      setPanels([]);
      return;
    }
    const view = parsed.data;
    const range = override ?? resolveRange(view.range);
    setPanels(
      view.panels.map((panel): PanelView => {
        const valid = validatePanel(panel.component, panel.input);
        if ('code' in valid) return { id: panel.id, component: panel.component as ComponentName, problem: valid, actions: {} };
        const controller = new AbortController();
        controllers.current.push(controller);
        refreshing.current.set(panel.id, controller);
        run(valid.component, valid.input, { range, signal: controller.signal }).then(
          (result) => settle(panel.id, controller, 'code' in result ? failed(result) : result),
          (error: unknown) => settle(panel.id, controller, failed(wyrdProblem('internal', `The panel failed to load: ${String(error)}`)))
        );
        if ((valid.input as { live?: boolean }).live) {
          timers.current.push(setInterval(() => refresh(panel.id, valid, override, view.range, run), LIVE_MS));
        }
        const loading = { input: valid.input, result: { state: 'loading' } } as ComponentProps[ComponentName];
        return { id: panel.id, component: valid.component, props: loading, actions: {} };
      })
    );
  }

  /**
   * Re-read one live panel over a range re-resolved now, so a relative range
   * slides. The panel's previous load, initial or refresh, is aborted first so
   * it cannot settle over this one; the panel keeps its rows until this one
   * settles.
   */
  function refresh(id: string, valid: ValidPanel, override: AbsoluteRange | undefined, range: Range, run: PanelLoader) {
    const tick = new AbortController();
    controllers.current = [...controllers.current.filter((each) => !each.signal.aborted), tick];
    refreshing.current.get(id)?.abort();
    refreshing.current.set(id, tick);
    const done = () => {
      controllers.current = controllers.current.filter((each) => each !== tick);
    };
    run(valid.component, valid.input, { range: override ?? resolveRange(range), signal: tick.signal }).then(
      (result) => {
        settle(id, tick, 'code' in result ? failed(result) : result);
        done();
      },
      (error: unknown) => {
        settle(id, tick, failed(wyrdProblem('internal', `The panel failed to load: ${String(error)}`)));
        done();
      }
    );
  }

  /** Accept a load only from a controller of the current generation; a failure keeps the panel's input. */
  function settle(id: string, controller: AbortController, outcome: ComponentProps[ComponentName] | ReturnType<typeof failed>) {
    if (controller.signal.aborted || !controllers.current.includes(controller)) return;
    setPanels(
      panelsNow.current.map((panel) =>
        panel.id === id && panel.props
          ? { ...panel, props: ('state' in outcome ? { ...panel.props, result: outcome } : outcome) as ComponentProps[ComponentName] }
          : panel
      )
    );
  }

  /** Report one action's state on its panel, unless the panels were replaced since `from`. */
  function report(from: number, id: string, name: string, state: ActionState) {
    if (from !== generation.current) return;
    setPanels(panelsNow.current.map((panel) => (panel.id === id ? { ...panel, actions: { ...panel.actions, [name]: state } } : panel)));
  }

  async function act(id: string, component: ComponentName, intent: ActionIntent) {
    const from = generation.current;
    if (panelsNow.current.find((panel) => panel.id === id)?.actions[intent.name]?.state === 'pending') return;
    const valid = validateIntent(component, intent);
    if ('code' in valid) {
      report(from, id, intent.name, { state: 'error', problem: valid });
      return;
    }
    if (valid.name === 'chart.range') {
      setBrushed(valid.input as AbsoluteRange);
      return;
    }
    if (!onaction) {
      report(from, id, valid.name, { state: 'unavailable', reason: 'This host offers no navigation' });
      return;
    }
    report(from, id, valid.name, { state: 'pending' });
    try {
      report(from, id, valid.name, (await onaction(valid, id)) ?? { state: 'success' });
    } catch (error) {
      report(from, id, valid.name, { state: 'error', problem: wyrdProblem('internal', `The host action failed: ${String(error)}`) });
    }
  }

  return (
    <div className="wyrd-view" data-mode={mode} ref={root}>
      {!parsed.success ? (
        <EmptyState state="error" problem={inputProblem('View', parsed.error.issues[0])} />
      ) : (
        <>
          {parsed.data.title && <h2 className="wyrd-view-title">{parsed.data.title}</h2>}
          {brushed && (
            <p className="wyrd-view-range">
              Range <time dateTime={brushed.from}>{fmtInstant(parseInstant(brushed.from))}</time> –{' '}
              <time dateTime={brushed.to}>{fmtInstant(parseInstant(brushed.to))}</time>
              <ActionButton label="Reset range" onclick={() => setBrushed(undefined)} />
            </p>
          )}
          <div className={`wyrd-view-panels${narrow ? ' wyrd-view-narrow' : ''}`} ref={grid}>
            {ordered.map((panel) => {
              const View = VIEWS[panel.component];
              return (
                <div
                  key={panel.id}
                  className={`wyrd-view-panel${editable ? ' wyrd-view-editable' : ''}${draft?.id === panel.id ? ' wyrd-view-editing' : ''}`}
                  data-panel={panel.id}
                  data-component={panel.component}
                  style={boxStyle(panel.id)}
                >
                  {editable && (
                    <button
                      type="button"
                      className="wyrd-view-move"
                      aria-label={`Move or resize ${panel.id}`}
                      title="Drag to move. Arrows move, Shift+arrows resize, Enter keeps, Escape cancels."
                      onKeyDown={(event) => key(panel.id, event)}
                      onPointerDown={(event) => drag(panel.id, false, event)}
                      onBlur={commit}
                    >
                      ⠿
                    </button>
                  )}
                  <div className="wyrd-view-fill">
                    {panel.problem || !panel.props ? (
                      <EmptyState state="error" problem={panel.problem} />
                    ) : (
                      <View {...panel.props} actions={panel.actions} onaction={(intent: ActionIntent) => act(panel.id, panel.component, intent)} />
                    )}
                  </div>
                  {editable && (
                    <span className="wyrd-view-corner" role="presentation" title="Drag to resize" onPointerDown={(event) => drag(panel.id, true, event)} />
                  )}
                </div>
              );
            })}
          </div>
        </>
      )}
    </div>
  );
}
