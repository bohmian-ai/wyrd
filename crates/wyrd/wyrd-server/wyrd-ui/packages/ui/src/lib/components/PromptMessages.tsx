/**
 * An exact Prompt as authored, which is exactly what the provider receives:
 * provider, model and response format, then portable system text and
 * numbered turns, or the native format's body unchanged, extension fields
 * included. A response schema is a closed row naming its fields, opened on request.
 */
import type { PromptMessagesProps } from '../cards.js';
import { fmtYaml } from '../format.js';
import Code from './Code.js';
import EmptyState from './EmptyState.js';
import Panel from './Panel.js';
import './PromptMessages.css';

/** Splits text so odd parts are `{{placeholder}}` spans; display only, the server derives the variables. */
const PLACEHOLDER = /(\{\{[^{}]*\}\})/;
/** One content block as text; media keeps its literal source or `${media:name}` binding. */
const block = (part: { type: string; text?: string; source?: unknown }) =>
  part.type === 'text' ? (part.text ?? '') : `[${part.type}] ${typeof part.source === 'string' ? part.source : JSON.stringify(part.source)}`;

/** One turn as the provider receives it, its `{{variable}}` placeholders marked. */
function turn(label: string, heading: string, text: string, key?: number) {
  return (
    <section key={key} className="wyrd-prompt-messages-section wyrd-prompt-messages-turn" aria-label={label}>
      <h4 className="wyrd-prompt-messages-heading">{heading}</h4>
      <div className="wyrd-prompt-messages-bubble">
        {text.split(PLACEHOLDER).map((part, index) =>
          index % 2 ? (
            <span key={index} className="wyrd-prompt-messages-var">
              {part}
            </span>
          ) : (
            part
          )
        )}
      </div>
    </section>
  );
}

export default function PromptMessages({ input, result }: PromptMessagesProps) {
  if (result.state === 'loading') return <EmptyState state="loading" title={`Loading ${input.cardRef.name}@${input.cardRef.version}`} />;
  if (result.state === 'denied' || result.state === 'error') return <EmptyState state={result.state} problem={result.problem} />;
  if (result.state !== 'populated') return null;

  const spec = result.data;
  /** A named response format fits the chip; a schema is reference material, closed until asked for. */
  const schema = spec.response_format != null && typeof spec.response_format !== 'string' ? spec.response_format : undefined;
  const responseFormat = schema ? 'JSON schema' : (spec.response_format as string | null | undefined);
  /** The schema's top-level field names, so the closed row says what the response holds. */
  const fields = Object.keys((schema as { properties?: object } | undefined)?.properties ?? {}).join(', ');

  return (
    <Panel title="Prompt" note="exactly what the provider receives">
      <p className="wyrd-prompt-messages-chips">
        <span>provider {spec.provider}</span>
        <span>model {spec.model}</span>
        {spec.format && <span>native {spec.format}</span>}
        <span>response · {responseFormat ?? 'text'}</span>
      </p>
      {spec.body ? (
        <section className="wyrd-prompt-messages-section" aria-label="Native body">
          <h4 className="wyrd-prompt-messages-heading">Native body · unchanged</h4>
          <Code text={fmtYaml(spec.body)} language="yaml" />
        </section>
      ) : (
        <>
          {spec.system && turn('System', 'System', spec.system)}
          {(spec.messages ?? []).map((message, index) =>
            turn(`Message ${index + 1}`, `${index + 1} · ${message.role}`, typeof message.content === 'string' ? message.content : message.content.map(block).join('\n\n'), index)
          )}
          {!spec.system && <p className="wyrd-prompt-messages-none">No system message.</p>}
        </>
      )}
      {schema && (
        <details className="wyrd-prompt-messages-details" aria-label="Response format">
          <summary className="wyrd-prompt-messages-summary">Response format · JSON schema{fields ? ` · ${fields}` : ''}</summary>
          <Code text={JSON.stringify(schema, null, 2)} language="json" />
        </details>
      )}
      {spec.settings && Object.keys(spec.settings).length > 0 && (
        <section className="wyrd-prompt-messages-section" aria-label="Settings">
          <h4 className="wyrd-prompt-messages-heading">Settings</h4>
          <Code text={fmtYaml(spec.settings)} language="yaml" />
        </section>
      )}
    </Panel>
  );
}
