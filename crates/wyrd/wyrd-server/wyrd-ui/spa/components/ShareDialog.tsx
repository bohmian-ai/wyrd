/**
 * Explicit creation of one tenant-scoped short link. The target is captured
 * when the dialog opens, so a live or changing view cannot move the bounds
 * the user is looking at before the link is created.
 */
import { useId, useState, type FormEvent, type JSX, type ReactNode } from 'react';
import { useMutation } from '@tanstack/react-query';
import { Share2 } from 'lucide-react';
import { Button, CopyButton, Input, Modal, Notice, ProblemNotice } from '@spa/components/ui/core';
import type { ShortLinkTarget } from '@spa/generated/contracts';
import { postCreateShortLink } from '@spa/lib/http';
import { shownProblem } from '@spa/lib/problems';

export interface ShareDialogProps {
  readonly tenantKey: string;
  /** The view to share as displayed now, or null when it cannot be shared. */
  readonly buildTarget: () => ShortLinkTarget | null;
  readonly disabledReason?: string | null;
  readonly rangeSummary?: string;
  readonly triggerLabel?: string;
  /**
   * Draws what opens the dialog, in place of the Share button. A menu goes here
   * whole, so the dialog outlives the menu closing; it also shows `disabledReason`.
   */
  readonly trigger?: (open: () => void) => ReactNode;
}

interface FrozenShare {
  readonly target: ShortLinkTarget | null;
  readonly rangeSummary?: string;
}

export function ShareDialog({
  tenantKey,
  buildTarget,
  disabledReason,
  rangeSummary,
  triggerLabel = 'Share',
  trigger,
}: ShareDialogProps): JSX.Element {
  const formId = useId();
  const reasonId = useId();
  const [frozen, setFrozen] = useState<FrozenShare | null>(null);
  const create = useMutation({
    mutationFn: (target: ShortLinkTarget) => postCreateShortLink(tenantKey, { target }),
    retry: false,
  });
  const path = create.data
    ? `/t/${encodeURIComponent(tenantKey)}/s/${encodeURIComponent(create.data.link_id)}`
    : null;
  const url = path && `${window.location.origin}${path}`;

  function open() {
    create.reset();
    setFrozen({ target: buildTarget(), rangeSummary });
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    if (!frozen?.target || create.isPending || create.isSuccess) return;
    create.mutate(frozen.target);
  }

  return (
    <>
      {trigger ? (
        trigger(open)
      ) : (
        <>
          <Button
            type="button"
            size="xs"
            className="h-8"
            disabled={Boolean(disabledReason)}
            aria-describedby={disabledReason ? reasonId : undefined}
            onClick={open}
          >
            <Share2 size={12} aria-hidden="true" />
            {triggerLabel}
          </Button>
          {disabledReason && (
            <span id={reasonId} className="max-w-[260px] text-[11.5px] text-[var(--muted)]">
              {disabledReason}
            </span>
          )}
        </>
      )}
      <Modal
        open={frozen !== null}
        onOpenChange={(next) => {
          if (!next) setFrozen(null);
        }}
        title="Share link"
        subtitle="Creates one workspace link that expires automatically."
        footer={
          <>
            <Button type="button" onClick={() => setFrozen(null)}>
              Close
            </Button>
            {!url && (
              <Button
                type="submit"
                form={formId}
                variant="primary"
                disabled={create.isPending || !frozen?.target}
              >
                {create.isPending ? 'Creating…' : 'Create short link'}
              </Button>
            )}
          </>
        }
      >
        <form id={formId} onSubmit={submit} className="grid gap-3">
          <Notice
            tone="warn"
            title="Literal filter notice"
            detail="Shared links store literal filter text (including WHERE expressions and SQL) on the server for your workspace. Each recipient is reauthorized before filters or data are shown."
          />
          {frozen?.rangeSummary && (
            <p className="m-0 font-mono text-[12px] text-[var(--muted)]">{frozen.rangeSummary}</p>
          )}
          {frozen && !frozen.target && (
            <Notice tone="warn" title="Nothing to share" detail="This view is not ready to share yet." />
          )}
          {create.isError && (
            <ProblemNotice problem={shownProblem(create.error)} />
          )}
          {url && (
            <div className="grid gap-2">
              <Input readOnly value={url} aria-label="Short link URL" className="font-mono text-[12px]" />
              <div className="flex justify-end">
                <CopyButton text={url} label="Copy link" />
              </div>
            </div>
          )}
        </form>
      </Modal>
    </>
  );
}
