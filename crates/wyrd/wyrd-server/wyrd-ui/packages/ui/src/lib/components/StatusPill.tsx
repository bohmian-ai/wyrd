/**
 * A status badge. Tone drives border, label and tint; every non-neutral tone
 * carries a glyph so status never rests on hue alone.
 */
import './StatusPill.css';

/** The status a pill reports; `neutral` means no status. */
export type Tone = 'neutral' | 'ok' | 'warn' | 'danger' | 'running';

/** The tone of each Card lifecycle status. */
export const CARD_TONES: Readonly<Record<string, Tone>> = {
  active: 'ok',
  pending: 'running',
  deprecated: 'warn',
  expired: 'warn',
  failed: 'danger',
  deleted: 'neutral'
};

const GLYPHS: Record<Tone, string> = { neutral: '', ok: '✓', warn: '!', danger: '✕', running: '●' };

interface Props {
  tone?: Tone;
  label: string;
}

export default function StatusPill({ tone = 'neutral', label }: Props) {
  return (
    <span className="wyrd-status-pill" data-tone={tone}>
      {GLYPHS[tone] && <span aria-hidden="true">{GLYPHS[tone]}</span>}
      {label}
    </span>
  );
}
