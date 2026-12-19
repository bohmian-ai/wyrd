/**
 * Legacy SSR Settings pieces. Browser-safe controls live in `./controls` and
 * key lifecycle helpers live in `$lib/account`; only router-dependent
 * `UrlModal` remains here.
 */
import type { ReactNode } from 'react';
import { useNavigate } from 'react-router';
import { Modal } from '~/components/ui/core';

export { keyState } from '$lib/account';
export {
  DANGER,
  FIELD_ERROR,
  FOOT,
  HINT,
  IssuedKey,
  Mark,
  PRIMARY,
  PasswordInput,
  Pill,
  ROWS,
  Refused,
  Row,
  SECRET,
  SELECTED,
  SMALL,
  STATS,
  type Method,
} from './controls';

/** A confirmation whose open state lives in the URL: closing it navigates to `close`, which writes nothing. */
export function UrlModal({ title, close, footer, children }: { title: ReactNode; close: string; footer?: ReactNode; children: ReactNode }) {
  const navigate = useNavigate();
  return (
    <Modal
      open
      onOpenChange={(open) => {
        if (!open) void navigate(close, { preventScrollReset: true });
      }}
      title={title}
      footer={footer}
    >
      {children}
    </Modal>
  );
}
