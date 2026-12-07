/** One exact Card reference, `Kind/name@version`; a link only when the host supplies one. */
import type { CardRef } from '../contract.js';
import { fmtCardRef } from '../format.js';
import './CardRefChip.css';

interface Props {
  cardRef: CardRef;
  href?: string;
}

export default function CardRefChip({ cardRef, href }: Props) {
  const text = fmtCardRef(cardRef);
  const ref = <span className="wyrd-card-ref-chip-ref">{text}</span>;
  return href ? (
    <a className="wyrd-card-ref-chip" href={href} title={text}>
      {ref}
    </a>
  ) : (
    <span className="wyrd-card-ref-chip" title={text}>
      {ref}
    </span>
  );
}
