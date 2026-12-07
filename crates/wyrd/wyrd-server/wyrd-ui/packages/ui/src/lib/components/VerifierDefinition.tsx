/**
 * An exact Verifier as declared: its purpose, the graph of inputs, steps and
 * requirements, and the authored declaration of whichever node is selected.
 * Definition only: no execution state, and nothing here edits the Verifier.
 */
import { useState } from 'react';
import type { VerifierDefinitionData, VerifierDefinitionProps } from '../verifier.js';
import { fmtYaml } from '../format.js';
import Code from './Code.js';
import EmptyState from './EmptyState.js';
import Panel from './Panel.js';
import VerifierGraph from './VerifierGraph.js';
import './VerifierDefinition.css';

const WORDS = { input: 'Input', step: 'Step', req: 'Requirement' } as const;

/** One React key per graph object, so a new graph re-keys its drawing. */
const KEYS = new WeakMap<object, number>();
let lastKey = 0;
function keyOf(graph: object): number {
  let key = KEYS.get(graph);
  if (key === undefined) KEYS.set(graph, (key = ++lastKey));
  return key;
}

/** The authored block a node key names, exactly as the spec carries it. */
function declaration({ spec }: VerifierDefinitionData, key: string) {
  const [type, id] = key.split(/:(.*)/s) as [keyof typeof WORDS, string];
  const steps = spec.steps ?? [];
  const owner = steps.find((step) => step.requirements?.some((each) => each.id === id));
  const block =
    type === 'input'
      ? spec.inputs?.[id]
      : type === 'step'
        ? steps.find((step) => step.id === id)
        : [...(spec.requirements ?? []), ...(owner?.requirements ?? [])].find((each) => each.id === id);
  if (block === undefined) return undefined;
  const where = type === 'req' ? (owner ? `judged after step ${owner.id}` : 'judged after every step') : undefined;
  return { title: `${WORDS[type]} ${id}`, where, yaml: fmtYaml(type === 'input' ? { [id]: block } : block) };
}

export default function VerifierDefinition({ input, result }: VerifierDefinitionProps) {
  const [selected, setSelected] = useState('');
  const shown = result.state === 'populated' && selected ? declaration(result.data, selected) : undefined;

  if (result.state === 'populated') {
    return (
      <div className="wyrd-verifier-definition">
        {result.data.spec.description ? <p className="wyrd-verifier-definition-description">{result.data.spec.description}</p> : null}
        <VerifierGraph key={keyOf(result.data.graph)} graph={result.data.graph} selected={selected} onselected={setSelected} />
        <Panel title={shown?.title ?? 'Declaration'} note={shown?.where}>
          {shown ? <Code text={shown.yaml} language="yaml" /> : <p className="wyrd-verifier-definition-hint">Select an input, step or requirement in the graph to read its declaration.</p>}
        </Panel>
      </div>
    );
  }
  if (result.state === 'loading') return <EmptyState state="loading" title={`Loading the definition of ${input.cardRef.name}@${input.cardRef.version}`} />;
  if (result.state !== 'empty') return <EmptyState state={result.state} problem={result.problem} />;
  return null;
}
