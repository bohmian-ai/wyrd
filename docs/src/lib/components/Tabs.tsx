import { Children, isValidElement, useId, useRef, useState, type KeyboardEvent, type ReactElement, type ReactNode } from 'react';

type TabProps = { label: string; children?: ReactNode };

/**
 * One panel inside a `<Tabs>`. A marker: the parent block reads its `label`
 * and renders the panel.
 */
export function Tab({ children }: TabProps) {
  return <>{children}</>;
}

/**
 * Generic tabs for non-language alternatives (YAML vs JSON, CLI vs SDK).
 * Children are `<Tab label="...">` panels; the first is active. Every panel
 * stays in the DOM, so prerendered HTML carries each variant. Keyboard
 * behavior follows the WAI-ARIA tabs pattern with automatic activation.
 */
export function Tabs({ children }: { children?: ReactNode }) {
  const uid = useId();
  const tabs = Children.toArray(children).filter((child): child is ReactElement<TabProps> => isValidElement(child));
  const [active, setActive] = useState(0);
  const buttons = useRef<(HTMLButtonElement | null)[]>([]);

  // Left/Right wrap, Home/End jump; the target tab is activated and focused.
  function onKeyDown(event: KeyboardEvent): void {
    const last = tabs.length - 1;
    const next = { ArrowRight: active === last ? 0 : active + 1, ArrowLeft: active === 0 ? last : active - 1, Home: 0, End: last }[event.key];
    if (next === undefined) return;
    event.preventDefault();
    setActive(next);
    buttons.current[next]?.focus();
  }

  return (
    <div className="tabs">
      <div className="tabs-strip" role="tablist">
        {tabs.map((tab, i) => (
          <button
            key={tab.props.label}
            ref={(el) => {
              buttons.current[i] = el;
            }}
            type="button"
            role="tab"
            id={`${uid}-tab-${i}`}
            aria-controls={`${uid}-panel-${i}`}
            aria-selected={active === i}
            tabIndex={active === i ? 0 : -1}
            className={active === i ? 'active' : undefined}
            onClick={() => setActive(i)}
            onKeyDown={onKeyDown}
          >
            {tab.props.label}
          </button>
        ))}
      </div>
      {tabs.map((tab, i) => (
        <div
          key={tab.props.label}
          className="tab-panel"
          role="tabpanel"
          id={`${uid}-panel-${i}`}
          aria-labelledby={`${uid}-tab-${i}`}
          tabIndex={active === i ? 0 : -1}
          hidden={active !== i}
        >
          {tab.props.children}
        </div>
      ))}
    </div>
  );
}
