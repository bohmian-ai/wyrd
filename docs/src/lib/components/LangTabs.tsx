import { Children, isValidElement, type ReactElement, type ReactNode } from 'react';
import { LANGS, setLang, useLang, type Lang } from '@/lib/lang';

type LangTabProps = { lang: Lang; children?: ReactNode };

/**
 * One language panel inside a `<LangTabs>`. A marker: the parent block reads
 * its `lang` and renders the panel.
 */
export function LangTab({ children }: LangTabProps) {
  return <>{children}</>;
}

/**
 * The multi-language device: a segmented control above mirrored code panels.
 * `langs` names the panels this block has. The choice is shared and persisted,
 * so flipping it here flips every block on every page; a block without the
 * reader's language shows its first panel. Every panel stays in the DOM, so
 * prerendered HTML carries each code variant; inactive ones are hidden.
 */
export function LangTabs({ langs, children }: { langs: Lang[]; children?: ReactNode }) {
  const chosen = useLang();
  const active = langs.includes(chosen) ? chosen : langs[0];
  const panels = Children.toArray(children).filter((child): child is ReactElement<LangTabProps> => isValidElement(child));

  return (
    <div className="langtabs">
      <div className="lt-strip" role="tablist" aria-label="Language">
        {LANGS.filter((l) => langs.includes(l.id)).map((l) => (
          <button
            key={l.id}
            type="button"
            role="tab"
            aria-selected={active === l.id}
            className={active === l.id ? 'active' : undefined}
            onClick={() => setLang(l.id)}
          >
            {l.label}
          </button>
        ))}
      </div>
      <div className="lt-panels">
        {panels.map((panel) => (
          <div key={panel.props.lang} className="langtab" data-lang={panel.props.lang} hidden={panel.props.lang !== active}>
            {panel.props.children}
          </div>
        ))}
      </div>
    </div>
  );
}
