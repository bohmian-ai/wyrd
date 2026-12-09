/** Copies one text to the clipboard and says so on the button. Local feedback; copying is not a host action. */
import { useState } from 'react';

export default function CopyButton({ label, text }: { label: string; text: string | (() => string) }) {
  const [copied, setCopied] = useState<'Copied' | 'Copy failed'>();

  async function copy() {
    try {
      await navigator.clipboard.writeText(typeof text === 'function' ? text() : text);
      setCopied('Copied');
    } catch {
      setCopied('Copy failed');
    }
    setTimeout(() => setCopied(undefined), 1500);
  }

  return (
    <button type="button" className={`btn btn-sm${copied === 'Copied' ? ' btn-copied' : ''}`} onClick={copy}>
      <span aria-live="polite">{copied ?? label}</span>
    </button>
  );
}
