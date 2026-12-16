// @vitest-environment jsdom
/**
 * The trace workstation: the inspector follows the host's selection and keeps
 * its dock and fits the live workspace, the waterfall reads one fixed 0–100ms
 * trace, and the graph draws every loaded span with its recorded parent
 * links, a self-parent included. An inward duration sits on an opaque surface
 * above its bar, and Errors only keeps the selected span and its path.
 */
import { act, type ReactNode } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { MemoryRouter } from 'react-router';
import { afterEach, beforeAll, expect, test, vi } from 'vitest';
import type { RecordDetailProps, TraceWaterfallProps } from 'wyrd-ai-ui/loaders';
import { LiveTraceWaterfall, type ThreadLinks } from './TraceWaterfall';

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  // React Flow measures its pane; jsdom has no layout, so these report nothing.
  globalThis.ResizeObserver ??= class {
    observe() {}
    unobserve() {}
    disconnect() {}
  } as unknown as typeof ResizeObserver;
  (globalThis as { DOMMatrixReadOnly?: unknown }).DOMMatrixReadOnly ??= class {
    m22 = 1;
  };
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  document.body.innerHTML = '';
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

const TRACE = '7f3a9c21e4b0d18e7f3a9c21e4b0d18e';
const SPAN_COLUMNS = ['span_id', 'parent_span_id', 'name', 'service_name', 'start_time_unix_nano', 'duration_nano', 'status_code'];
/** id, parent, name, service, start ms, duration ms. */
type Spec = readonly [string, string | null, string, string, number, number];

/** A start under one second after the trace's first instant, as the span read returns it. */
const nanos = (ms: number) => `2026-12-16T14:58:58.${String(Math.round(ms * 1e6)).padStart(9, '0')}Z`;
function trace(spans: readonly Spec[]): TraceWaterfallProps {
  return {
    input: { traceId: TRACE },
    result: {
      state: 'populated',
      data: {
        columns: SPAN_COLUMNS.map((name) => ({ name })),
        rows: spans.map(([id, parent, name, service, start, duration]) => [id, parent, name, service, nanos(start), duration * 1e6, 0]),
      },
    },
  } as unknown as TraceWaterfallProps;
}

/** A fixed 0–100ms trace: a root, same and changed Services, a 0.01ms leaf, five and four repeated calls. */
const SPANS: readonly Spec[] = [
  ['root', null, 'desk.request', 'desk', 0, 100],
  ['load', 'root', 'load_context', 'desk', 0, 10],
  ['agent', 'root', 'support-agent', 'agent', 10, 80],
  ...[1, 2, 3, 4, 5].map((i): Spec => [`c${i}`, 'agent', 'tool.call', 'agent', 10 + i * 10, 5]),
  ['cache', 'root', 'cache.hit', 'desk', 50, 0.01],
  ['gw', 'root', 'gateway.invoke', 'gateway', 90, 10],
  ...[1, 2, 3, 4].map((i): Spec => [`r${i}`, 'gw', 'route', 'gateway', 90 + i * 2, 1]),
];
const WATERFALL = trace(SPANS);

const LINKS: ThreadLinks = {
  card: (ref) => `/t/acme/cards/detail?kind=${ref.kind}&name=${ref.name}&version=${ref.version}`,
  span: (traceId, spanId, service) => `/t/acme/observe/traces/${traceId}?span=${spanId}${service ? `&service=${service}` : ''}`,
};

const RECORD_COLUMNS = ['trace_id', 'span_id', 'name', 'service_name', 'start_time_unix_nano', 'duration_nano', 'status_code', 'kind', 'attributes', 'links', 'subject_kind', 'subject_name', 'subject_version'];
function record(spanId: string, row: { subject?: readonly (string | null)[]; links?: unknown; attributes?: Record<string, unknown> }): RecordDetailProps {
  const span = SPANS.find((s) => s[0] === spanId)!;
  const [kind, name, version] = row.subject ?? [null, null, null];
  return {
    input: { traceId: TRACE, spanId },
    result: {
      state: 'populated',
      data: {
        columns: RECORD_COLUMNS.map((each) => ({ name: each })),
        rows: [[TRACE, spanId, span[2], span[3], nanos(span[4]), span[5] * 1e6, 1, 3, JSON.stringify(row.attributes ?? {}), row.links ?? [], kind, name, version]],
      },
    },
  } as unknown as RecordDetailProps;
}

type Props = Parameters<typeof LiveTraceWaterfall>[0];
function mount(props: Props) {
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  const render = (next: Props) => act(() => root.render(<MemoryRouter>{(<LiveTraceWaterfall {...next} />) as ReactNode}</MemoryRouter>));
  render(props);
  return { container, render };
}

const $ = <T extends Element = HTMLElement>(within: ParentNode, selector: string) => within.querySelector<T & HTMLElement>(selector);
const all = (within: ParentNode, selector: string) => [...within.querySelectorAll<HTMLElement>(selector)];
const row = (container: ParentNode, spanId: string) => $(container, `[role="treeitem"][data-span="${spanId}"]`);
const shownSpans = (container: ParentNode) => all(container, '[role="treeitem"][data-span]').map((each) => each.dataset.span);
const press = (target: Element, key: string) => act(() => void target.dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true })));
const click = (target: Element | null) => act(() => target!.dispatchEvent(new MouseEvent('click', { bubbles: true })));
const pointer = (target: Element, type: string, clientX = 0) => act(() => void target.dispatchEvent(new MouseEvent(type, { clientX, bubbles: true })));
const button = (container: ParentNode, label: string) =>
  all(container, 'button').find((each) => each.getAttribute('aria-label') === label || each.textContent?.trim() === label) ?? null;
function type(input: HTMLInputElement, value: string) {
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!;
  act(() => {
    setter.call(input, value);
    input.dispatchEvent(new Event('input', { bubbles: true }));
  });
}
const rect = (width: number, height: number) => ({ left: 0, top: 0, right: width, bottom: height, width, height, x: 0, y: 0, toJSON() {} }) as DOMRect;

test('trace inspector follows selection and keeps dock', () => {
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue(rect(1200, 800));
  const onSelectSpan = vi.fn();
  const base: Props = { waterfall: WATERFALL, selectFirst: false, onSelectSpan, onFilterAction: vi.fn(), links: LINKS };
  const view = mount({ ...base, detail: <p>Trace facts</p> });
  const inspector = () => $(view.container, '[aria-label="Inspector"]')!;
  expect(inspector().textContent).toBe('Trace facts');
  expect(all(view.container, '[aria-selected="true"]')).toEqual([]);

  click(row(view.container, 'agent'));
  expect(onSelectSpan).toHaveBeenLastCalledWith('agent');
  const linked = record('agent', {
    subject: ['Agent', 'support-agent', '2.4.0'],
    links: [{ trace_id: 'a3ce929d0e0e47364bf92f3577b34da6', span_id: '4be1a07c9d22e6f1', attributes: { 'service.name': 'billing' } }],
    attributes: { 'wyrd.card_uid': '01JFE4KQ96BD', 'wyrd.run_id': '01JFE4' },
  });
  view.render({ ...base, selectedSpanId: 'agent', record: linked });
  const thread = () => $(view.container, '[aria-label="Thread"]');
  const roles = () => all(thread()!, 'li').map((each) => [each.dataset.role, $(each, 'a')?.getAttribute('href') ?? null]);
  expect(roles()).toEqual([
    ['Declared', '/t/acme/cards/detail?kind=Agent&name=support-agent&version=2.4.0'],
    ['Observed', '/t/acme/observe/traces/a3ce929d0e0e47364bf92f3577b34da6?span=4be1a07c9d22e6f1&service=billing'],
    ['Called', null],
    ['Judged', null],
    ['Retained', null],
  ]);
  expect(all(thread()!, 'li[data-missing]').map((each) => each.dataset.role)).toEqual(['Called', 'Judged', 'Retained']);
  expect(inspector().textContent).toContain('01JFE4KQ96BD');
  expect(all(inspector(), 'a').map((each) => each.textContent)).not.toContain('01JFE4KQ96BD');
  expect($(inspector(), '[role="tablist"]')).not.toBeNull();
  expect(button(inspector(), 'Logs for this span')).not.toBeNull();

  click(button(view.container, 'Dock inspector below'));
  const separator = () => $(view.container, '[role="separator"]')!;
  expect(separator().getAttribute('aria-orientation')).toBe('horizontal');
  const before = inspector().style.height;
  press(separator(), 'ArrowUp');
  const resized = inspector().style.height;
  expect(parseInt(resized)).toBeGreaterThan(parseInt(before));
  for (let i = 0; i < 100; i++) press(separator(), 'ArrowUp');
  expect(parseInt(inspector().style.height)).toBeLessThanOrEqual(800);
  for (let i = 0; i < 100; i++) press(separator(), 'ArrowDown');
  press(separator(), 'ArrowUp');
  const kept = inspector().style.height;

  click(row(view.container, 'load'));
  expect(onSelectSpan).toHaveBeenLastCalledWith('load');
  const partial = record('load', {
    subject: ['Agent', 'support-agent', null],
    links: [{ trace_id: TRACE, span_id: 'load' }, { trace_id: 'not-hex', span_id: '4be1a07c9d22e6f1' }],
    attributes: { 'wyrd.card_uid': '01JFE4KQ96BD', 'wyrd.subject': 'Agent/support-agent' },
  });
  view.render({ ...base, selectedSpanId: 'load', record: partial });
  expect(thread()).toBeNull();
  expect(separator().getAttribute('aria-orientation')).toBe('horizontal');
  expect(inspector().style.height).toBe(kept);
  expect(all(inspector(), 'a')).toEqual([]);
  expect(row(view.container, 'load')!.getAttribute('aria-selected')).toBe('true');
});

const waterfallOf = (container: ParentNode) => $(container, '[role="region"][aria-label="Waterfall"]')!;
const bar = (container: ParentNode, spanId: string) => $(row(container, spanId)!, '[data-bar]');
const filter = (container: ParentNode) => $<HTMLInputElement>(container, 'input[aria-label="Filter spans"]')!;

// Each bar carries its duration at its end, flipped inward near the right edge; no Duration column.
test('waterfall a', () => {
  const view = mount({ waterfall: WATERFALL, onSelectSpan: vi.fn() });
  click(button(view.container, 'Expand all'));
  const header = $(waterfallOf(view.container), '[data-axis]')!;
  expect(header.textContent).not.toContain('Duration');
  for (const spanId of shownSpans(view.container)) {
    const extent = $(row(view.container, spanId!)!, '[data-extent]')!;
    expect($(extent, '[data-bar]')).not.toBeNull();
    expect($(extent, '[data-duration]')).not.toBeNull();
  }
  const flip = (spanId: string) => $(row(view.container, spanId)!, '[data-duration]')!.dataset.flip;
  expect(flip('root')).toBe('inward');
  expect(flip('gw')).toBe('inward');
  expect(flip('load')).toBe('outward');
  expect($(row(view.container, 'load')!, '[data-duration]')!.textContent).toBe('10ms');
});

// A Service is named beside the root and wherever it changes from the parent; no Service column.
test('waterfall b', () => {
  const view = mount({ waterfall: WATERFALL, onSelectSpan: vi.fn() });
  click(button(view.container, 'Expand all'));
  expect($(waterfallOf(view.container), '[data-axis]')!.textContent).not.toContain('Service');
  const service = (spanId: string) => $(row(view.container, spanId)!, '[data-service]')?.textContent ?? null;
  expect(['root', 'load', 'agent', 'cache', 'gw', 'r1'].map(service)).toEqual(['desk', null, 'agent', null, 'gateway', null]);
});

// Rows are 26px, leaf bars 12px, a 0.01ms bar keeps a 2px minimum, and connectors meet the row middle.
test('waterfall c', () => {
  const view = mount({ waterfall: WATERFALL, onSelectSpan: vi.fn() });
  click(button(view.container, 'Expand all'));
  expect(row(view.container, 'load')!.style.height).toBe('26px');
  expect(bar(view.container, 'load')!.style.height).toBe('12px');
  const tiny = bar(view.container, 'cache')!;
  expect(parseFloat(tiny.style.width)).toBeLessThan(0.1);
  expect(tiny.style.minWidth).toBe('2px');
  const elbow = $(row(view.container, 'load')!, '[data-elbow]')!;
  expect(elbow.style.top).toBe('13px');
});

// Search marks a folded match, opens only its ancestors, and clearing it restores the reader's folds.
test('waterfall d', () => {
  const view = mount({ waterfall: WATERFALL, onSelectSpan: vi.fn() });
  click(button(row(view.container, 'agent')!, 'Expand support-agent'));
  expect(shownSpans(view.container)).not.toContain('r1');
  type(filter(view.container), 'route');
  const routes = ['r1', 'r2', 'r3', 'r4'].map((id) => row(view.container, id)!);
  expect(routes.map((each) => [each.getAttribute('aria-level'), each.dataset.match])).toEqual(Array(4).fill(['3', '']));
  expect(row(view.container, 'gw')!.getAttribute('aria-expanded')).toBe('true');
  expect(row(view.container, 'gw')!.dataset.match).toBeUndefined();
  expect($(routes[0], 'mark')!.textContent).toBe('route');
  expect(shownSpans(view.container)).toContain('load');
  type(filter(view.container), '');
  expect(shownSpans(view.container)).not.toContain('r1');
  expect(row(view.container, 'gw')!.getAttribute('aria-expanded')).toBe('false');
  expect(row(view.container, 'agent')!.getAttribute('aria-expanded')).toBe('true');
});

// Arrow keys move one roving focus in visible order, separately from selection; Enter selects once.
test('waterfall e', () => {
  const onSelectSpan = vi.fn();
  const view = mount({ waterfall: WATERFALL, onSelectSpan, selectFirst: false });
  click(button(view.container, 'Collapse all'));
  const focused = () => (document.activeElement as HTMLElement | null)?.dataset.span;
  const selected = () => all(view.container, '[aria-selected="true"]').map((each) => each.dataset.span);
  expect(all(view.container, '[role="treeitem"][tabindex="0"]').map((each) => each.dataset.span)).toEqual(['root']);
  act(() => row(view.container, 'root')!.focus());
  press(document.activeElement!, 'ArrowRight');
  expect([focused(), row(view.container, 'root')!.getAttribute('aria-expanded')]).toEqual(['root', 'true']);
  press(document.activeElement!, 'ArrowRight');
  expect(focused()).toBe('load');
  press(document.activeElement!, 'ArrowDown');
  expect(focused()).toBe('agent');
  press(document.activeElement!, 'ArrowUp');
  expect(focused()).toBe('load');
  press(document.activeElement!, 'ArrowLeft');
  expect(focused()).toBe('root');
  expect(selected()).toEqual([]);
  expect(onSelectSpan).not.toHaveBeenCalled();
  press(document.activeElement!, 'Enter');
  expect(onSelectSpan.mock.calls).toEqual([['root']]);
  expect(all(view.container, '[role="treeitem"][tabindex="0"]').map((each) => each.dataset.span)).toEqual(['root']);
});

function zoomTo(container: ParentNode, from: number, to: number) {
  const minimap = $(container, '[aria-label="Trace overview"]')!;
  vi.spyOn(minimap, 'getBoundingClientRect').mockReturnValue(rect(200, 34));
  pointer(minimap, 'pointerdown', from * 2);
  pointer(minimap, 'pointermove', to * 2);
  pointer(minimap, 'pointerup', to * 2);
}

// Brushing the minimap 25→75ms hides bars outside, clips crossing bars, and Reset zoom restores all.
test('waterfall f', () => {
  const view = mount({ waterfall: WATERFALL, onSelectSpan: vi.fn() });
  click(button(view.container, 'Expand all'));
  const minimapBars = () => all($(view.container, '[aria-label="Trace overview"]')!, '[data-mini]').length;
  expect(minimapBars()).toBe(SPANS.length);
  zoomTo(view.container, 25, 75);
  expect(minimapBars()).toBe(SPANS.length);
  expect(bar(view.container, 'load')).toBeNull();
  expect(bar(view.container, 'gw')).toBeNull();
  expect([bar(view.container, 'root')!.style.left, bar(view.container, 'root')!.style.width]).toEqual(['0%', '100%']);
  expect([bar(view.container, 'agent')!.style.left, bar(view.container, 'agent')!.style.width]).toEqual(['0%', '100%']);
  expect(bar(view.container, 'cache')!.style.minWidth).toBe('2px');
  const ticks = all($(waterfallOf(view.container), '[data-axis]')!, '[data-tick]').map((each) => each.textContent);
  expect([ticks[0], ticks.at(-1)]).toEqual(['25ms', '75ms']);
  click(button(view.container, 'Reset zoom'));
  expect(bar(view.container, 'load')).not.toBeNull();
  expect(bar(view.container, 'gw')).not.toBeNull();
  expect(button(view.container, 'Reset zoom')).toBeNull();
});

const tooltip = (container: ParentNode) => $(container, '[role="tooltip"]');
const leave = (target: Element) => act(() => void target.dispatchEvent(new MouseEvent('pointerout', { bubbles: true, relatedTarget: document.body })));

// Hovering a clipped bar shows its exact recorded start, end and duration; leaving clears it.
test('waterfall g', () => {
  const view = mount({ waterfall: WATERFALL, onSelectSpan: vi.fn() });
  zoomTo(view.container, 25, 75);
  const drawn = bar(view.container, 'agent')!;
  pointer(drawn, 'pointerover');
  expect(tooltip(view.container)!.textContent).toBe('support-agent · start 10ms · end 90ms · 80ms');
  leave(drawn);
  expect(tooltip(view.container)).toBeNull();
});

// The tooltip belongs to the drawn bar: the empty timeline beside it shows none, and times keep their nanoseconds.
test('waterfall tooltip binds to bars at nanosecond precision', () => {
  const precise = trace([
    ['p', null, 'root', 'a', 0, 100],
    ['n', 'p', 'precise', 'a', 10.000123, 0.000456],
  ]);
  const view = mount({ waterfall: precise, onSelectSpan: vi.fn() });
  const extent = $(row(view.container, 'n')!, '[data-extent]')!;
  pointer(extent, 'pointerover');
  expect(tooltip(view.container)).toBeNull();
  leave(extent);
  pointer(bar(view.container, 'n')!, 'pointerover');
  expect(tooltip(view.container)!.textContent).toBe('precise · start 10.000123ms · end 10.000579ms · 0.000456ms');
});

// A span with duration that only touches the brushed interval's edge is outside it; a minimum-width bar near the right edge grows leftward, inside the plot.
test('waterfall brush excludes edge-touching spans and keeps minimum bars in the plot', () => {
  const view = mount({ waterfall: WATERFALL, onSelectSpan: vi.fn(), selectFirst: false });
  click(button(view.container, 'Expand all'));
  zoomTo(view.container, 25, 60);
  const group = $(view.container, '[role="treeitem"][data-group]')!;
  const segments = all(group, '[data-segment]');
  // c1 ends at 25ms and c5 starts at 60ms: each only touches an edge.
  expect(segments.map((each) => each.dataset.segment)).toEqual(['c2', 'c3', 'c4']);
  const nearRight = segments[2];
  expect(nearRight.style.left).toBe('');
  expect(parseFloat(nearRight.style.right)).toBeCloseTo((100 * 5) / 35, 3);
  expect(nearRight.style.minWidth).toBe('2px');
  const nearLeft = segments[0];
  expect(parseFloat(nearLeft.style.left)).toBeCloseTo((100 * 5) / 35, 3);
  expect(nearLeft.style.right).toBe('');
});

// Enter on a folded run expands it and moves focus to its first member, as ArrowRight does; nothing is selected.
test('waterfall Enter on a folded run focuses its first member', () => {
  const onSelectSpan = vi.fn();
  const view = mount({ waterfall: WATERFALL, onSelectSpan, selectFirst: false });
  click(button(view.container, 'Expand all'));
  const group = $(view.container, '[role="treeitem"][data-group]')!;
  act(() => group.focus());
  press(group, 'Enter');
  expect((document.activeElement as HTMLElement | null)?.dataset.span).toBe('c1');
  expect($(view.container, '[role="treeitem"][data-group]')).toBeNull();
  expect(onSelectSpan).not.toHaveBeenCalled();
});

// Orphans group only under one recorded parent; a run whose Service changes from its parent names it; nothing selected paints no run selected.
test('waterfall runs respect recorded parents, name changed Services and are never selected by default', () => {
  const view = mount({
    waterfall: trace([
      ['a', null, 'desk.request', 'desk', 0, 100],
      ...[1, 2, 3, 4, 5].map((i): Spec => [`t${i}`, 'a', 'tool.call', 'tools', i * 10, 5]),
      ...[1, 2, 3, 4, 5, 6].map((i): Spec => [`o${i}`, i <= 3 ? 'gone-1' : 'gone-2', 'retry', 'desk', 60 + i, 1]),
    ]),
    onSelectSpan: vi.fn(),
    selectFirst: false,
  });
  const groups = all(view.container, '[role="treeitem"][data-group]');
  expect(groups.map((each) => each.dataset.members)).toEqual(['t1 t2 t3 t4 t5']);
  expect(shownSpans(view.container).filter((id) => id!.startsWith('o'))).toEqual(['o1', 'o2', 'o3', 'o4', 'o5', 'o6']);
  expect($(groups[0], '[data-service]')?.textContent).toBe('tools');
  expect(groups[0].className).not.toContain('bg-[var(--declare-soft)]');
  expect(all(view.container, '.font-semibold')).toEqual([]);
});

// A search that matches only a Service, the parent's inherited one included, marks that Service on the row in Waterfall and Tree.
test('waterfall and tree highlight Service-only matches', () => {
  const view = mount({ waterfall: WATERFALL, onSelectSpan: vi.fn() });
  type(filter(view.container), 'gateway');
  for (const mode of ['waterfall', 'tree']) {
    click(button(view.container, mode));
    const route = row(view.container, 'r1')!;
    expect(route.dataset.match).toBe('');
    expect($(route, '[data-service] mark')?.textContent).toBe('gateway');
    expect($(row(view.container, 'gw')!, 'mark')?.textContent).toBe('gateway');
    expect($(row(view.container, 'load')!, 'mark')).toBeNull();
  }
});

// Selecting a nested span in the graph after Collapse all reveals its path in Waterfall and Tree and keeps every other fold.
test('graph selection reveals its path in collapsed views', () => {
  const onSelectSpan = vi.fn();
  const props: Props = { waterfall: trace(GRAPH), onSelectSpan, selectFirst: false };
  const view = mount(props);
  click(button(view.container, 'Collapse all'));
  expect(shownSpans(view.container)).toEqual(['1']);
  click(button(view.container, 'graph'));
  click(all(view.container, '.react-flow__node button[data-span]').find((each) => each.dataset.span === '10')!);
  expect(onSelectSpan).toHaveBeenLastCalledWith('10');
  view.render({ ...props, selectedSpanId: '10' });
  for (const mode of ['waterfall', 'tree']) {
    click(button(view.container, mode));
    expect(row(view.container, '10')!.getAttribute('aria-selected')).toBe('true');
    expect(row(view.container, '1')!.getAttribute('aria-expanded')).toBe('true');
    expect(row(view.container, '2')!.getAttribute('aria-expanded')).toBe('false');
    expect(shownSpans(view.container)).not.toContain('8');
  }
});

/** A ResizeObserver whose callbacks a test calls when it changes the measured size. */
function resizable() {
  const callbacks: (() => void)[] = [];
  vi.stubGlobal(
    'ResizeObserver',
    class {
      constructor(callback: () => void) {
        callbacks.push(callback);
      }
      observe() {}
      unobserve() {}
      disconnect() {}
    },
  );
  return () => act(() => callbacks.forEach((callback) => callback()));
}

// At 390px the inspector docks below; docked right it never takes more than half the band, and a narrowed band clamps it.
test('trace inspector fits the live workspace', () => {
  const resized = resizable();
  const measured = vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue(rect(390, 700));
  const view = mount({ waterfall: WATERFALL, onSelectSpan: vi.fn(), selectFirst: false, detail: <p>Trace facts</p> });
  const inspector = () => $(view.container, '[aria-label="Inspector"]')!;
  const separator = () => $(view.container, '[role="separator"]')!;
  expect(separator().getAttribute('aria-orientation')).toBe('horizontal');
  expect(parseInt(inspector().style.height)).toBeLessThanOrEqual(700 - 240);
  click(button(view.container, 'Dock inspector right'));
  expect(parseInt(inspector().style.width)).toBe(195);

  measured.mockReturnValue(rect(1200, 700));
  resized();
  expect(parseInt(inspector().style.width)).toBe(384);
  measured.mockReturnValue(rect(500, 700));
  resized();
  expect(parseInt(inspector().style.width)).toBe(260);
  press(separator(), 'ArrowLeft');
  expect(parseInt(inspector().style.width)).toBe(260);
});

// Five repeated sibling calls fold into one row with five segments; four stay apart; never across parents.
test('waterfall h', () => {
  const onSelectSpan = vi.fn();
  const view = mount({ waterfall: WATERFALL, onSelectSpan, selectFirst: false });
  click(button(view.container, 'Expand all'));
  const group = () => $(view.container, '[role="treeitem"][data-group]');
  expect(group()!.dataset.members).toBe('c1 c2 c3 c4 c5');
  expect(group()!.textContent).toContain('tool.call');
  expect(group()!.textContent).toContain('×5');
  expect(all(group()!, '[data-segment]').length).toBe(5);
  expect(shownSpans(view.container).filter((id) => id!.startsWith('c'))).toEqual(['cache']);
  expect(shownSpans(view.container).filter((id) => id!.startsWith('r'))).toEqual(['root', 'r1', 'r2', 'r3', 'r4']);
  click(button(group()!, 'Expand 5 tool.call'));
  expect(group()).toBeNull();
  expect(shownSpans(view.container).filter((id) => /^c\d$/.test(id!))).toEqual(['c1', 'c2', 'c3', 'c4', 'c5']);
  click(button(row(view.container, 'c1')!, 'Collapse 5 tool.call') ?? button(view.container, 'Collapse 5 tool.call'));
  expect(group()).not.toBeNull();
  type(filter(view.container), 'tool');
  expect(group()).toBeNull();
  type(filter(view.container), '');
  expect(group()).not.toBeNull();
  view.render({ waterfall: WATERFALL, onSelectSpan, selectFirst: false, selectedSpanId: 'c3' });
  expect(group()).toBeNull();
  expect(row(view.container, 'c3')!.getAttribute('aria-selected')).toBe('true');

  const apart = trace([
    ['p', null, 'root', 'a', 0, 100],
    ['p1', 'p', 'left', 'a', 0, 50],
    ...[1, 2, 3].map((i): Spec => [`x${i}`, 'p1', 'x', 'a', i, 1]),
    ['p2', 'p', 'right', 'a', 50, 50],
    ...[4, 5].map((i): Spec => [`x${i}`, 'p2', 'x', 'a', 50 + i, 1]),
  ]);
  view.render({ waterfall: apart, onSelectSpan, selectFirst: false });
  click(button(view.container, 'Expand all'));
  expect(group()).toBeNull();
  expect(shownSpans(view.container)).toEqual(['p', 'p1', 'x1', 'x2', 'x3', 'p2', 'x4', 'x5']);
});

/** Ten spans over three Services with nine parent links, five of them repeated calls. */
const GRAPH: readonly Spec[] = [
  ['1', null, 'desk.request', 'desk', 0, 100],
  ['2', '1', 'support-agent', 'agent', 1, 60],
  ...[3, 4, 5, 6, 7].map((i): Spec => [String(i), '1', 'tool.call', 'tools', i * 5, 4]),
  ['8', '2', 'prompt.render', 'agent', 40, 5],
  ['9', '2', 'chat.completions', 'agent', 50, 10],
  ['10', '3', 'cache.read', 'tools', 16, 1],
];
const ORPHANS: readonly Spec[] = GRAPH.map(([id, parent, ...rest]): Spec => [id, id === '8' ? '99' : id === '9' ? '10' : id === '10' ? '9' : parent, ...rest]);
/** Span 10 recorded as its own parent. */
const SELF: readonly Spec[] = GRAPH.map(([id, parent, ...rest]): Spec => [id, id === '10' ? '10' : parent, ...rest]);

test('graph preserves every real span and selection', () => {
  const onSelectSpan = vi.fn();
  for (const [spans, edges] of [
    [GRAPH, ['1->2', '1->3', '1->4', '1->5', '1->6', '1->7', '2->8', '2->9', '3->10']],
    [ORPHANS, ['1->2', '1->3', '1->4', '1->5', '1->6', '1->7', '10->9', '9->10']],
    [SELF, ['1->2', '1->3', '1->4', '1->5', '1->6', '1->7', '2->8', '2->9', '10->10']],
  ] as const) {
    onSelectSpan.mockClear();
    document.body.innerHTML = '';
    const props: Props = { waterfall: trace(spans), onSelectSpan, selectFirst: false };
    const view = mount(props);
    click(button(view.container, 'graph'));
    const nodes = () => all(view.container, '.react-flow__node button[data-span]');
    expect(nodes().map((each) => each.dataset.span).sort()).toEqual(spans.map((s) => s[0]).sort());
    expect(all(view.container, '[data-testid^="rf__edge-"]').map((each) => each.dataset.testid!.slice('rf__edge-'.length)).sort()).toEqual([...edges].sort());
    expect($(view.container, '[data-testid="rf__node-99"]')).toBeNull();
    // A self-parent is drawn as a loop over its node, not dropped.
    if (spans === SELF) expect($(view.container, '[data-testid="rf__edge-10->10"] path')?.getAttribute('d')).toMatch(/^M .* C /);
    const nine = nodes().find((each) => each.dataset.span === '9')!;
    expect(nine.textContent).toContain('chat.completions');
    expect(nine.textContent).toContain('agent');
    expect(nine.textContent).toContain('10ms');
    click(nine);
    expect(onSelectSpan.mock.calls).toEqual([['9']]);
    view.render({ ...props, selectedSpanId: '9', detail: <p>span nine</p> });
    expect(nodes().filter((each) => each.getAttribute('aria-pressed') === 'true').map((each) => each.dataset.span)).toEqual(['9']);
    click(button(view.container, 'waterfall'));
    expect(row(view.container, '9')!.getAttribute('aria-selected')).toBe('true');
    click(button(view.container, 'tree'));
    expect(row(view.container, '9')!.getAttribute('aria-selected')).toBe('true');
    click(button(view.container, 'graph'));
    expect(nodes().filter((each) => each.getAttribute('aria-pressed') === 'true').map((each) => each.dataset.span)).toEqual(['9']);
    expect($(view.container, '[aria-label="Inspector"]')!.textContent).toBe('span nine');
  }
});

// An inward duration sits on an opaque surface above its bar's end, so the bar never strikes through it, and leaves the bar's hover to the bar.
test('waterfall inward duration sits on a surface above its bar', () => {
  const view = mount({ waterfall: WATERFALL, onSelectSpan: vi.fn() });
  const extent = $(row(view.container, 'root')!, '[data-extent]')!;
  const label = $(extent, '[data-duration]')!;
  expect(label.dataset.flip).toBe('inward');
  expect(label.textContent).toBe('100ms');
  // Drawn after the bar and stacked over it, on the row's own surface.
  const [drawnBar] = all(extent, '[data-bar]');
  expect(drawnBar.compareDocumentPosition(label) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  expect(label.className).toMatch(/\bz-\[1\]/);
  expect(drawnBar.className).not.toMatch(/\bz-/);
  expect(label.className).toContain('bg-[var(--surface)]');
  expect(label.className).toContain('pointer-events-none');
  // An outward label lies beyond the bar's end and needs no surface.
  const outward = $(row(view.container, 'load')!, '[data-duration]')!;
  expect(outward.dataset.flip).toBe('outward');
  expect(outward.className).not.toContain('bg-[var(--surface)]');
  // The bar under the label still shows its hover card.
  pointer(drawnBar, 'pointerover');
  expect(tooltip(view.container)!.textContent).toContain('desk.request');
});

// Errors only keeps the span selected in the graph, and the path to it, visible and selected in Waterfall and Tree.
test('Errors only keeps a span selected in the graph visible in Waterfall and Tree', () => {
  const failing = trace(GRAPH);
  // Span 8 failed; 10, under 3, succeeded.
  (failing.result as unknown as { data: { rows: unknown[][] } }).data.rows.find((each) => each[0] === '8')![6] = 2;
  const onSelectSpan = vi.fn();
  const props: Props = { waterfall: failing, onSelectSpan, selectFirst: false };
  const view = mount(props);
  click(button(view.container, 'Errors only'));
  expect(shownSpans(view.container)).toEqual(['1', '2', '8']);
  click(button(view.container, 'graph'));
  click(all(view.container, '.react-flow__node button[data-span]').find((each) => each.dataset.span === '10')!);
  expect(onSelectSpan).toHaveBeenLastCalledWith('10');
  view.render({ ...props, selectedSpanId: '10' });
  for (const mode of ['waterfall', 'tree']) {
    click(button(view.container, mode));
    expect(button(view.container, 'Errors only')!.getAttribute('aria-pressed')).toBe('true');
    expect(shownSpans(view.container)).toEqual(['1', '2', '8', '3', '10']);
    expect(row(view.container, '10')!.getAttribute('aria-selected')).toBe('true');
  }
});
