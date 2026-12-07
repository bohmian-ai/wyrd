/**
 * One node of a Verifier graph inside React Flow: a stage heading, an input
 * slot, a step with its attached requirements, or a whole-Verifier
 * requirement. Declared facts, plus the recorded state the owning graph
 * supplies for an execution; selection comes from the owning graph.
 */
import { createContext, useContext } from 'react';
import { Handle, Position, type NodeProps } from '@xyflow/react';
import type { NodeState } from '../execution.js';
import type { DefinitionInput, DefinitionRequirement, DefinitionStep } from '../verifier.js';
import StatusMark from './StatusMark.js';
import './VerifierGraphNode.css';

/** What the owning graph shares with its nodes and edges. */
export interface GraphSelection {
  readonly selected: string;
  /** Recorded state by node key, when the graph shows an execution. */
  readonly states?: Readonly<Record<string, NodeState>>;
  select(key: string): void;
}
/** The context of a graph's `GraphSelection`. */
export const SELECTION = createContext<GraphSelection>({ selected: '', select: () => {} });

/** The data of one graph node. */
export type GraphNodeData =
  | { readonly type: 'stage'; readonly text: string }
  | { readonly type: 'input'; readonly node: DefinitionInput }
  | { readonly type: 'step'; readonly node: DefinitionStep; readonly needs: string }
  | { readonly type: 'req'; readonly node: DefinitionRequirement };

const P = 'wyrd-verifier-graph-node';
const cx = (...names: (string | false | undefined)[]) => names.filter(Boolean).join(' ');

function recorded(state: NodeState | undefined) {
  return state ? (
    <span className={`${P}-state`} data-status={state.value}>
      <StatusMark value={state.value} label={state.word} />
    </span>
  ) : null;
}

export default function VerifierGraphNode({ data: raw }: NodeProps) {
  const data = raw as unknown as GraphNodeData;
  const graph = useContext(SELECTION);

  if (data.type === 'stage') {
    return (
      <div className={`${P}-stage`} data-stage={data.text}>
        {data.text}
      </div>
    );
  }

  const node = data.node;
  const on = graph.selected === node.key;
  const state = graph.states?.[node.key];
  return (
    <div className={cx(P, on && `${P}-sel`, state?.dim && `${P}-dim`, state?.wait && `${P}-wait`)}>
      {data.type !== 'input' && <Handle type="target" position={Position.Left} isConnectable={false} />}
      <button
        type="button"
        className={`${P}-button ${P}-main`}
        data-node={node.key}
        aria-pressed={on}
        title={'statement' in node ? node.statement : node.detail}
        onClick={() => graph.select(node.key)}
      >
        <span className={`${P}-row`}>
          {data.type === 'req' && (
            <span className={`${P}-glyph`} aria-hidden="true">
              ◇
            </span>
          )}
          <span className={`${P}-id`}>{node.id}</span>
          {data.type === 'req' && recorded(state)}
          <span className={`${P}-kind`}>{node.kind}</span>
        </span>
        {data.type === 'step' ? (
          <>
            {state ? (
              <span className={`${P}-row`}>{recorded(state)}</span>
            ) : (
              <span className={`${P}-sub ${P}-mono ${P}-needs`} title={data.needs}>
                {data.needs}
              </span>
            )}
            <span className={`${P}-sub ${P}-mono`}>{data.node.detail}</span>
            {data.node.chips.length > 0 && (
              <span className={`${P}-row`}>
                {data.node.chips.map((chip) => (
                  <span key={chip} className={`${P}-chip`}>
                    {chip}
                  </span>
                ))}
              </span>
            )}
          </>
        ) : data.type === 'input' && state?.wait ? (
          <span className={`${P}-sub ${P}-warn`}>not provided yet</span>
        ) : (
          <span className={`${P}-sub`}>{data.type === 'req' ? data.node.statement : data.node.detail}</span>
        )}
      </button>
      {data.type === 'step' &&
        data.node.requirements.map((each) => (
          <button
            key={each.key}
            type="button"
            className={cx(`${P}-button`, `${P}-attached`, graph.selected === each.key && `${P}-sel`)}
            data-node={each.key}
            aria-pressed={graph.selected === each.key}
            title={each.statement}
            onClick={() => graph.select(each.key)}
          >
            <span className={`${P}-glyph`} aria-hidden="true">
              ◇
            </span>
            <span className={`${P}-id ${P}-small`}>{each.id}</span>
            {recorded(graph.states?.[each.key])}
            <span className={`${P}-kind`}>{each.kind}</span>
          </button>
        ))}
      {data.type !== 'req' && <Handle type="source" position={Position.Right} isConnectable={false} />}
    </div>
  );
}
