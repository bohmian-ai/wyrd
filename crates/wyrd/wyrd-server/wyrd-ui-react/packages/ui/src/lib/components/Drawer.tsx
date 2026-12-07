/**
 * A side panel on the native modal <dialog>: focus trapping, Escape and the
 * backdrop come from the platform, and a click on the backdrop closes it like
 * Escape. The host owns `open`; closing reports through `onclose`.
 * A host may widen it with `width` (never past the viewport), replace the
 * title text with a `heading` (the title stays its accessible name) and add
 * header `tools` before Close.
 */
import { useEffect, useRef, type MouseEvent, type ReactNode } from 'react';
import './Drawer.css';

interface Props {
  open: boolean;
  title: string;
  onclose: () => void;
  children: ReactNode;
  width?: string;
  heading?: ReactNode;
  tools?: ReactNode;
}

export default function Drawer({ open, title, onclose, children, width = '480px', heading, tools }: Props) {
  const dialog = useRef<HTMLDialogElement>(null);

  useEffect(() => {
    const element = dialog.current;
    if (!element) return;
    if (open && !element.open) element.showModal();
    if (!open && element.open) element.close();
  }, [open]);

  /** A backdrop click lands on the dialog itself but outside its box. */
  function backdrop(event: MouseEvent<HTMLDialogElement>) {
    const box = dialog.current?.getBoundingClientRect();
    if (event.target === dialog.current && box && (event.clientX < box.left || event.clientX > box.right || event.clientY < box.top || event.clientY > box.bottom)) onclose();
  }

  return (
    // Escape is the keyboard equivalent of the backdrop click.
    <dialog ref={dialog} className="wyrd-drawer" aria-label={title} onClose={onclose} onClick={backdrop} style={{ width: `min(${width}, 100vw)` }}>
      <header className="wyrd-drawer-head">
        <div className="wyrd-drawer-heading">{heading ?? <h2 className="wyrd-drawer-title">{title}</h2>}</div>
        <span className="wyrd-drawer-tools">
          {tools}
          <button type="button" className="wyrd-drawer-close" aria-label={`Close ${title}`} onClick={onclose}>
            ✕{' '}
            <span className="wyrd-drawer-esc" aria-hidden="true">
              Esc
            </span>
          </button>
        </span>
      </header>
      <div className="wyrd-drawer-body">{children}</div>
    </dialog>
  );
}
