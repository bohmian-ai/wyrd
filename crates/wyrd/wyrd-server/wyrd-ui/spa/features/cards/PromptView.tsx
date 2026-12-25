/** An authored Prompt: its portable messages in order, or the provider's own request body as written. */
import { Fragment } from 'react';
import { Bot, Settings2, User, type LucideIcon } from 'lucide-react';
import { CodeBlock } from '@spa/components/ui/CodeBlock';
import { cn } from '@spa/components/ui/core';
import type { ContentBlock, PromptSpec } from '@spa/generated/contracts';
import { fmtCode } from '@spa/lib/format';
import { Facts, NOTE, PAD } from './parts';

/** Text with its `{{name}}` and `${name}` placeholders marked. Display only: the server names the variables. */
export function Template({ text }: { readonly text: string }) {
  return text.split(/(\{\{[^{}]*\}\}|\$\{[^{}]*\})/).map((part, index) =>
    index % 2 === 1 ? (
      <code key={index} className="rounded-sm bg-[var(--declare-soft)] px-1 py-0.5 font-mono text-[12px] text-[var(--declare)]">
        {part}
      </code>
    ) : (
      <Fragment key={index}>{part}</Fragment>
    ),
  );
}

const ROLES: Readonly<Record<string, LucideIcon>> = { system: Settings2, user: User, assistant: Bot };

function Message({ role, number, content }: { readonly role: string; readonly number?: number; readonly content: string | readonly ContentBlock[] }) {
  const Icon = ROLES[role] ?? User;
  const blocks = typeof content === 'string' ? [content] : content;
  return (
    <li className="grid grid-cols-[150px_minmax(0,1fr)] gap-x-4 max-[740px]:grid-cols-1 max-[740px]:gap-y-2">
      <span className="flex items-center gap-2.5 self-start text-[13px] font-semibold text-[var(--muted)]">
        <span className="inline-flex h-7 w-7 items-center justify-center rounded-md bg-[var(--declare-soft)] text-[var(--declare)]">
          <Icon size={15} aria-hidden="true" />
        </span>
        {fmtCode(role)}
        {number !== undefined && <span className="font-mono text-[12px] font-normal">{String(number).padStart(2, '0')}</span>}
      </span>
      <div className="grid min-w-0 gap-2 border-b border-[var(--border-soft)] pt-1 pb-4 text-[14px] leading-[1.65] text-[var(--text)]">
        {blocks.map((block, index) =>
          typeof block === 'string' ? (
            <div key={index} className="whitespace-pre-wrap [overflow-wrap:anywhere]">
              <Template text={block} />
            </div>
          ) : 'text' in block && typeof block.text === 'string' ? (
            <div key={index} className="whitespace-pre-wrap [overflow-wrap:anywhere]">
              <Template text={block.text} />
            </div>
          ) : (
            <CodeBlock key={index} code={JSON.stringify(block, null, 2)} language="json" maxHeight="max-h-[180px]" />
          ),
        )}
      </div>
    </li>
  );
}

/** The provider, model and declared settings of a Prompt. */
export function PromptFacts({ spec }: { readonly spec: PromptSpec }) {
  return (
    <Facts
      items={[
        ['Provider', spec.provider],
        ['Model', spec.model],
        ['Format', spec.format],
        ['Response', spec.response_format && (typeof spec.response_format === 'string' ? spec.response_format : 'JSON schema')],
        ...Object.entries(spec.settings ?? {}).map(
          ([name, value]) =>
            [fmtCode(name), value === null ? undefined : Array.isArray(value) ? value.join(', ') : String(value)] as const,
        ),
      ]}
    />
  );
}

export function PromptMessages({ spec }: { readonly spec: PromptSpec }) {
  if (spec.body) {
    return (
      <div className={cn(PAD, 'py-4')}>
        <CodeBlock code={JSON.stringify(spec.body, null, 2)} language="json" label="Native request body" copyable maxHeight="max-h-[560px]" />
      </div>
    );
  }
  const messages = spec.messages ?? [];
  if (!spec.system && messages.length === 0) return <p className={cn(NOTE, PAD, 'py-4')}>This version declares no messages.</p>;
  return (
    <ol aria-label="Messages" className={cn(PAD, 'm-0 grid list-none gap-4 py-5')}>
      {spec.system && <Message role="system" content={spec.system} />}
      {messages.map((message, index) => (
        <Message key={index} role={message.role} number={index + 1} content={message.content} />
      ))}
    </ol>
  );
}

/** Any structured response format, which its one-word fact cannot show. */
export function ResponseSchema({ spec }: { readonly spec: PromptSpec }) {
  if (!spec.response_format || typeof spec.response_format === 'string') return null;
  return (
    <div className={cn(PAD, 'pb-4')}>
      <CodeBlock code={JSON.stringify(spec.response_format, null, 2)} language="json" label="Response format" copyable />
    </div>
  );
}
