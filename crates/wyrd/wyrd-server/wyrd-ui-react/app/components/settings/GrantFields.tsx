import { useState } from 'react';
import { CARD_KINDS, SCOPE_TYPES } from '$lib/access';
import { Field, Input, Select } from '~/components/ui/primitives';
import { RolePicker } from './RolePicker';

const SCOPES = SCOPE_TYPES.map(([value, label]) => [value, value === 'all' ? 'The whole workspace' : label] as const);

/**
 * The role and explicit scope of one grant, shared by the invitation and grant
 * forms. Roles come from the Role picker's server pages. The scope starts at
 * the whole workspace; any other scope asks for its references, and the server
 * decides which of the role's operations apply there.
 */
export function GrantFields(picker: { pick?: 'choices' | 'select'; exclude?: readonly string[]; initial?: string }) {
  const [type, setType] = useState<string>('all');
  const text = (name: string, label: string, options: { value?: string; hint?: string } = {}) => (
    <Field label={label} hint={options.hint}>
      <Input className="font-mono" name={name} required autoComplete="off" defaultValue={options.value} />
    </Field>
  );
  return (
    <>
      <RolePicker {...picker} />
      <Field label="Applies to" hint={type === 'all' ? 'Every resource in this workspace, now and later.' : undefined}>
        <Select name="scopeType" required value={type} onChange={(event) => setType(event.currentTarget.value)}>
          {SCOPES.map(([value, label]) => (
            <option key={value} value={value}>
              {label}
            </option>
          ))}
        </Select>
      </Field>
      {(type === 'card_family' || type === 'card_version') && (
        <>
          <Field label="Card kind">
            <Select name="cardKind" required>
              {CARD_KINDS.map((kind) => (
                <option key={kind} value={kind}>
                  {kind}
                </option>
              ))}
            </Select>
          </Field>
          {text('cardName', 'Card name', type === 'card_family' ? { hint: 'Covers every version of this Card, including versions registered later.' } : {})}
          {type === 'card_version' && text('cardUid', 'Card UID', { hint: 'Only this exact version. A later version of the Card is not covered.' })}
        </>
      )}
      {(type === 'bifrost_schema' || type === 'bifrost_table') && (
        <>
          {text('catalog', 'Catalog', { value: 'bifrost' })}
          {text('schema', 'Schema')}
          {type === 'bifrost_table' && text('tableUid', 'Table UID')}
        </>
      )}
      {(type === 'gateway_deployment' || type === 'gateway_model') && (
        <>
          {text('deployment', 'Deployment')}
          {type === 'gateway_model' && text('model', 'Model')}
        </>
      )}
      {type === 'github_connection' && text('connection', 'Connection ID')}
      {type === 'tool' && text('tool', 'Tool')}
    </>
  );
}
