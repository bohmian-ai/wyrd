/**
 * Legacy SSR primitives barrel. Browser-safe primitives live in `./core`;
 * only router-dependent `LinkTabs` remains in this module.
 */
import type { ReactNode } from 'react';
import { NavLink } from 'react-router';
import { TAB, TAB_ACTIVE, TAB_STRIP, cn } from './core';

export {
  Badge,
  Button,
  CONTROL,
  Checkbox,
  CopyButton,
  Drawer,
  EYEBROW,
  EmptyState,
  FOCUS,
  Field,
  Input,
  KeyValueList,
  LINK,
  MONO,
  MetricCard,
  Modal,
  Notice,
  PageHeader,
  RadixSelect,
  RadixTabs,
  Section,
  Select,
  TD,
  Textarea,
  Tabs,
  WyrdLogo,
  cn,
  type BadgeTone,
  type OverlayProps,
} from './core';

/** Route-based tabs: each item is a `NavLink`, active when its route matches. */
export function LinkTabs({
  tabs,
  className,
  'aria-label': ariaLabel,
}: {
  tabs: readonly { to: string; label: ReactNode; end?: boolean }[];
  className?: string;
  'aria-label': string;
}) {
  return (
    <nav aria-label={ariaLabel} className={cn(TAB_STRIP, className)}>
      {tabs.map((tab) => (
        <NavLink key={tab.to} to={tab.to} end={tab.end} className={({ isActive }) => cn(TAB, isActive && TAB_ACTIVE)}>
          {tab.label}
        </NavLink>
      ))}
    </nav>
  );
}
