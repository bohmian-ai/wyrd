import { Fragment } from 'react';

/**
 * At-a-glance summary block for a generated card reference page: kind and
 * purpose, the required fields, and the optional-field count. The generator
 * passes data; the `.wyrd-defs` definition-list recipe in docs.css owns the
 * presentation. The inline required list is capped at four names so the block
 * stays scannable; the full field set is the generated table below it.
 */
export function CardSummary({
  kind,
  title,
  purpose,
  required,
  optionalCount
}: {
  kind: string;
  title: string;
  purpose: string;
  required: string[];
  optionalCount: number;
}) {
  const shown = required.slice(0, 4);
  return (
    <dl className="wyrd-defs">
      <dt data-kind={kind}>{title}</dt>
      <dd>{purpose}</dd>
      <dt>Required</dt>
      <dd>
        {shown.length
          ? shown.map((name, i) => (
              <Fragment key={name}>
                <code>{name}</code>
                {i < shown.length - 1 && ', '}
              </Fragment>
            ))
          : 'none required'}
      </dd>
      <dt>Optional</dt>
      <dd>{optionalCount} additional spec fields — see table below.</dd>
    </dl>
  );
}
