/**
 * The one code block: text highlighted by the grammar of the language its
 * caller knows (JSON, YAML or TOML for values and declarations, a path's
 * extension for source), with an optional line gutter. Light in light mode, the dark field in dark mode.
 * Colour is decoration only: the text is exactly the source, selectable and
 * copyable, and never becomes markup. A long block keeps a bounded height and
 * scrolls, so machine text never pushes the page's own content out of view.
 */
import { Fragment, useMemo } from 'react';
import { tokenize, type GutterLine, type Language, type Token } from '../highlight.js';
import './Code.css';

interface Props {
  /** The text to show. */
  text: string;
  /** The language whose grammar highlights the text; `text` is plain. */
  language: Language;
  /** One entry per line of `text`: draw a line-number gutter and line marks. */
  gutter?: readonly GutterLine[];
  /** The block's accessible name. */
  label?: string;
}

const line = (tokens: Token[]) =>
  tokens.map((token, index) =>
    token.role ? (
      <span key={index} data-role={token.role}>
        {token.text}
      </span>
    ) : (
      token.text
    )
  );

export default function Code({ text, language, gutter, label }: Props) {
  const lines = useMemo(() => tokenize(text, language), [text, language]);
  return (
    // A scrolling block must be reachable by keyboard.
    <pre className="wyrd-code" tabIndex={0} data-language={language} aria-label={label}>
      {lines.map((tokens, index) => {
        const end = index < lines.length - 1 ? '\n' : null;
        return gutter ? (
          <span key={index} className="wyrd-code-ln" data-mark={gutter[index]?.mark}>
            <span className="wyrd-code-no" aria-hidden="true">
              {gutter[index]?.no}
            </span>
            {line(tokens)}
            {end}
          </span>
        ) : (
          <Fragment key={index}>
            {line(tokens)}
            {end}
          </Fragment>
        );
      })}
    </pre>
  );
}
