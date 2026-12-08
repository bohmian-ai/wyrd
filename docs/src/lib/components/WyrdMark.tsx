/**
 * The Wyrd mark: exact README geometry (brand/gen-theme.mjs owns it),
 * recolored by the docs theme in docs.css: wings `--declare`, spine
 * `--evidence`, outline `--text` in light and `--bg` in dark. Recolor, never
 * redraw. Pass `label={null}` where adjacent text already names the mark.
 */
export function WyrdMark({ size = 24, label = 'Wyrd' }: { size?: number; label?: string | null }) {
  const name = label === null ? { 'aria-hidden': true } : { role: 'img', 'aria-label': label };
  return (
    <svg className="wyrd-mark" viewBox="0 0 100 100" width={size} height={size} {...name} xmlns="http://www.w3.org/2000/svg">
      <path className="w" d="M42 92 L30 92 L6 8 L22 8 Z" strokeWidth="2" />
      <path className="w" d="M58 92 L70 92 L94 8 L78 8 Z" strokeWidth="2" />
      <path className="s" d="M44 8 h12 v84 h-12 z" strokeWidth="2" />
    </svg>
  );
}
