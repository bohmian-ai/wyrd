/** How every page names and opens one exact Card version. */
import type { ReactNode } from 'react';
import { Link } from '@tanstack/react-router';
import {
  Bot,
  Box,
  Database,
  FlaskConical,
  GitBranch,
  MessageSquare,
  Network,
  Package,
  Server,
  ShieldCheck,
  type LucideIcon,
} from 'lucide-react';
import { FOCUS, cn } from '@spa/components/ui/core';
import type { CardKind } from '@spa/generated/contracts';
import type { CardSearch } from '@spa/lib/investigation';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';

export const KIND_ICONS: Readonly<Record<CardKind, LucideIcon>> = {
  Data: Database,
  Model: Box,
  Artifact: Package,
  Experiment: FlaskConical,
  Prompt: MessageSquare,
  Agent: Bot,
  Mcp: Network,
  Service: Server,
  Verifier: ShieldCheck,
  Repository: GitBranch,
};

export interface NamedCard {
  readonly kind: CardKind;
  readonly name: string;
  readonly version: string;
  readonly uid?: string | null;
}

/** The search of the page showing exactly `card`, which no newer version can replace. */
export function cardSearch({ kind, name, version, uid }: NamedCard): CardSearch {
  return { kind, name, version, ...(uid && { uid }) };
}

/** Opens one exact Card version. */
export function CardLink({
  card,
  className,
  children,
}: {
  readonly card: NamedCard;
  readonly className?: string;
  /** The Card's name and version when absent. */
  readonly children?: ReactNode;
}) {
  const { tenant } = useTenantSession();
  return (
    <Link
      to={`/t/${encodeURIComponent(tenant)}/cards/detail` as never}
      search={cardSearch(card) as never}
      title={`${card.kind}/${card.name}@${card.version}`}
      className={cn(
        'min-w-0 truncate rounded-sm font-medium text-[var(--declare)] no-underline hover:underline',
        FOCUS,
        'focus-visible:-outline-offset-2',
        className,
      )}
    >
      {children ?? (
        <>
          {card.name} <span className="font-mono text-[12px] font-normal">v{card.version}</span>
        </>
      )}
    </Link>
  );
}
