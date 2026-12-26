/**
 * Shared investigation toolbar controls: timezone-aware time range picker,
 * brush reset, live polling with hold, arrival count and resume, Share, and
 * the Open in Query handoff. Also the typed control for one query variable.
 */
import { useState, type ReactNode } from 'react';
import { Link } from '@tanstack/react-router';
import { ArrowLeft, Calendar, ChevronDown, Clock, ExternalLink, Pause, Play, Radio, RotateCcw } from 'lucide-react';
import { ShareDialog } from '@spa/components/ShareDialog';
import { Badge, Button, Dropdown, FOCUS, Input, MENU_ROW, Modal, Notice, SelectMenu, cn } from '@spa/components/ui/core';
import type { QueryParam, ScalarType, ShortLinkTarget } from '@spa/generated/contracts';
import {
  TIME_PRESETS,
  fmtTimestamp,
  fromDateTimeInput,
  presetRange,
  toDateTimeInput,
  type TimeZoneMode,
  type UtcRange,
} from '@spa/lib/time';

export interface InvestigationLinksProps {
  readonly tenantKey: string;
  readonly range: UtcRange;
  readonly timeZone: TimeZoneMode;
  /** The view to share as displayed now, or null when it cannot be shared. */
  readonly shareTarget: () => ShortLinkTarget | null;
  readonly shareDisabledReason?: string | null;
  readonly openInQuery?: { readonly sql: string; readonly params?: readonly QueryParam[] };
  /** `topbar` draws borderless controls for the shell's 48px top bar. */
  readonly placement?: 'bar' | 'topbar';
  /** Draws what opens the share dialog, such as a menu holding it, in place of the Share button. */
  readonly shareTrigger?: (open: () => void) => ReactNode;
}

/** Where a view can go from here: its SQL in Query, and a short link to it. */
export function InvestigationLinks({
  tenantKey,
  range,
  timeZone,
  shareTarget,
  shareDisabledReason,
  openInQuery,
  placement = 'bar',
  shareTrigger,
}: InvestigationLinksProps) {
  const topbar = placement === 'topbar';
  const share = (
    <ShareDialog
      tenantKey={tenantKey}
      buildTarget={shareTarget}
      disabledReason={shareDisabledReason}
      rangeSummary={`${fmtTimestamp(range.from, timeZone)} → ${fmtTimestamp(range.to, timeZone)}`}
      trigger={shareTrigger}
    />
  );
  return (
    <>
      {openInQuery && (
        <Link
          to={`/t/${encodeURIComponent(tenantKey)}/query` as never}
          search={
            {
              sql: openInQuery.sql,
              ...(openInQuery.params && openInQuery.params.length > 0
                ? { params: JSON.stringify(openInQuery.params) }
                : {}),
            } as never
          }
          title={topbar ? 'Open in Query' : undefined}
          className={
            topbar
              ? cn(
                  'inline-flex h-7 items-center gap-1.5 rounded-md px-2 text-[13px] font-medium whitespace-nowrap text-[var(--text)] no-underline hover:bg-[var(--surface-hover)] hover:text-[var(--declare)]',
                  FOCUS,
                )
              : 'inline-flex h-8 items-center gap-1.5 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-2.5 text-[12px] font-medium text-[var(--text)] no-underline hover:bg-[var(--surface-hover)]'
          }
        >
          <ExternalLink size={topbar ? 14 : 12} aria-hidden="true" />
          <span className={cn(topbar && 'max-[900px]:sr-only')}>Open in Query</span>
        </Link>
      )}
      {topbar ? (
        // The bar has no room for the reason, so it becomes the tooltip and stays in the accessible description.
        <span
          title={shareDisabledReason ?? undefined}
          className="inline-flex [&>button]:h-7 [&>button]:border-transparent [&>span]:sr-only"
        >
          {share}
        </span>
      ) : (
        share
      )}
    </>
  );
}

/** A window as a control reads it → "14:00 – 15:00 UTC", dated unless it is all today, to the second within an hour. */
function rangeLabel(range: UtcRange, timeZone: TimeZoneMode): string {
  const zone = timeZone === 'utc' ? 'UTC' : undefined;
  const [from, to] = [new Date(range.from), new Date(range.to)];
  const day = new Intl.DateTimeFormat('en-US', { dateStyle: 'short', timeZone: zone });
  const today = day.format(new Date());
  const text = new Intl.DateTimeFormat('en-US', {
    ...((day.format(from) !== today || day.format(to) !== today) && { month: 'short', day: 'numeric' }),
    hour: '2-digit',
    minute: '2-digit',
    ...(to.getTime() - from.getTime() < 60 * 60_000 && { second: '2-digit' }),
    hourCycle: 'h23',
    timeZone: zone,
  }).formatRange(from, to);
  return `${text} ${timeZone === 'utc' ? 'UTC' : 'Local'}`;
}

/** Undoes the last brushed range; absent until there is one. */
export function ResetZoomButton({
  investigation: { canResetZoom, resetZoom },
}: {
  readonly investigation: { readonly canResetZoom: boolean; readonly resetZoom: () => void };
}) {
  if (!canResetZoom) return null;
  return (
    <Button
      type="button"
      size="xs"
      variant="ghost"
      onClick={resetZoom}
      className="h-6 bg-[var(--declare-soft)] text-[12px] text-[var(--declare)]"
    >
      <ArrowLeft size={13} aria-hidden="true" />
      Reset zoom
    </Button>
  );
}

export interface InvestigationBarProps {
  readonly tenantKey: string;
  readonly range: UtcRange;
  readonly onRangeChange: (next: UtcRange) => void;
  readonly canResetRange?: boolean;
  readonly onResetRange?: () => void;
  readonly timeZone: TimeZoneMode;
  readonly onTimeZoneChange: (next: TimeZoneMode) => void;
  readonly live?: boolean;
  readonly onLiveToggle?: (next: boolean) => void;
  readonly liveHeld?: boolean;
  readonly liveArrivals?: number;
  readonly onLiveResume?: () => void;
  /** The view to share as displayed now, or null when it cannot be shared. Leave out when the page places `InvestigationLinks` itself. */
  readonly shareTarget?: () => ShortLinkTarget | null;
  readonly shareDisabledReason?: string | null;
  readonly openInQuery?: { readonly sql: string; readonly params?: readonly QueryParam[] };
  /** `toolbar` folds the range controls into one menu and joins the caller's own row. */
  readonly variant?: 'default' | 'toolbar';
  /** Controls a toolbar shows between the range and Live. */
  readonly children?: ReactNode;
}

export function InvestigationBar({
  tenantKey,
  range,
  onRangeChange,
  canResetRange = false,
  onResetRange,
  timeZone,
  onTimeZoneChange,
  live,
  onLiveToggle,
  liveHeld = false,
  liveArrivals = 0,
  onLiveResume,
  shareTarget,
  shareDisabledReason,
  openInQuery,
  variant = 'default',
  children,
}: InvestigationBarProps) {
  const [customOpen, setCustomOpen] = useState(false);
  const [draftFrom, setDraftFrom] = useState(() => toDateTimeInput(range.from, timeZone));
  const [draftTo, setDraftTo] = useState(() => toDateTimeInput(range.to, timeZone));
  const [rangeError, setRangeError] = useState<string | null>(null);

  const toolbar = variant === 'toolbar';
  const exactRange = `${fmtTimestamp(range.from, timeZone)} → ${fmtTimestamp(range.to, timeZone)}`;

  function openCustom() {
    setDraftFrom(toDateTimeInput(range.from, timeZone));
    setDraftTo(toDateTimeInput(range.to, timeZone));
    setRangeError(null);
    setCustomOpen(true);
  }

  function applyCustom() {
    const parsedFrom = fromDateTimeInput(draftFrom, timeZone);
    const parsedTo = fromDateTimeInput(draftTo, timeZone);
    if (!parsedFrom || !parsedTo || Date.parse(parsedFrom) >= Date.parse(parsedTo)) {
      setRangeError('Start time must precede end time.');
      return;
    }
    setCustomOpen(false);
    onRangeChange({ from: parsedFrom, to: parsedTo });
  }

  const liveControls = onLiveToggle !== undefined && (
    <div className="inline-flex items-center gap-1.5">
      <Button
        type="button"
        size={toolbar ? 'sm' : 'xs'}
        variant={live && !toolbar ? 'primary' : 'default'}
        aria-pressed={live}
        onClick={() => onLiveToggle(!live)}
        className={toolbar ? cn('text-[13px]', live && 'bg-[var(--declare-soft)] text-[var(--declare)]') : 'h-8'}
      >
        {live ? (
          <Pause size={toolbar ? 14 : 12} aria-hidden="true" />
        ) : toolbar ? (
          <Radio size={14} aria-hidden="true" />
        ) : (
          <Play size={12} aria-hidden="true" />
        )}
        {live ? 'Pause live' : 'Live'}
      </Button>
      {live && liveHeld && (
        <Badge tone="warn" className="gap-1.5">
          <span>Held{liveArrivals > 0 ? ` · ${liveArrivals} new` : ''}</span>
          {onLiveResume && (
            <button
              type="button"
              onClick={onLiveResume}
              className="cursor-pointer border-0 bg-transparent p-0 font-semibold text-[var(--declare)] underline"
            >
              Resume
            </button>
          )}
        </Badge>
      )}
    </div>
  );

  const customRange = (
    <Modal
      open={customOpen}
      onOpenChange={setCustomOpen}
      title={`Custom range (${timeZone === 'utc' ? 'UTC' : 'Local time'})`}
      subtitle="Start and end timestamps resolve independently and persist as exact UTC bounds."
      footer={
        <>
          <Button type="button" onClick={() => setCustomOpen(false)}>
            Cancel
          </Button>
          <Button type="button" variant="primary" onClick={applyCustom}>
            Apply range
          </Button>
        </>
      }
    >
      <div className="grid gap-3">
        {rangeError && <Notice tone="warn" title="Invalid range" detail={rangeError} />}
        <label className="grid gap-1 text-[12.5px] font-medium">
          From ({timeZone.toUpperCase()})
          <Input
            type="datetime-local"
            value={draftFrom}
            onChange={(event) => setDraftFrom(event.currentTarget.value)}
          />
        </label>
        <label className="grid gap-1 text-[12.5px] font-medium">
          To ({timeZone.toUpperCase()})
          <Input
            type="datetime-local"
            value={draftTo}
            onChange={(event) => setDraftTo(event.currentTarget.value)}
          />
        </label>
      </div>
    </Modal>
  );

  if (toolbar) {
    const label = rangeLabel(range, timeZone);
    return (
      <>
        <Dropdown
          panelLabel="Time range"
          triggerLabel={`Time range ${label}`}
          triggerClassName="px-2.5 text-[13px]"
          trigger={
            <>
              <Clock size={15} aria-hidden="true" />
              <span title={exactRange}>{label}</span>
              <ChevronDown size={13} aria-hidden="true" className="text-[var(--muted)]" />
            </>
          }
        >
          {(close) => (
            <>
              <div className="grid grid-cols-2">
                {TIME_PRESETS.map((preset) => (
                  <button
                    key={preset.id}
                    type="button"
                    className={MENU_ROW}
                    onClick={() => {
                      close();
                      onRangeChange(presetRange(preset.durationMs));
                    }}
                  >
                    {preset.label}
                  </button>
                ))}
              </div>
              <div className="mt-1 border-t border-[var(--border)] pt-1">
                <button
                  type="button"
                  aria-label="Custom time range"
                  className={MENU_ROW}
                  onClick={() => {
                    close();
                    openCustom();
                  }}
                >
                  <Calendar size={14} aria-hidden="true" />
                  Custom time range…
                </button>
                <button
                  type="button"
                  aria-label={`Timezone ${timeZone.toUpperCase()}`}
                  className={MENU_ROW}
                  onClick={() => onTimeZoneChange(timeZone === 'utc' ? 'local' : 'utc')}
                >
                  <Clock size={14} aria-hidden="true" />
                  Timezone
                  <span className="ml-auto text-[var(--muted)]">{timeZone === 'utc' ? 'UTC' : 'Local'}</span>
                </button>
              </div>
            </>
          )}
        </Dropdown>
        {children}
        {liveControls}
        {customRange}
      </>
    );
  }

  return (
    <div className="flex flex-wrap items-center gap-2">
      <div className="inline-flex items-center gap-1">
        <SelectMenu
          ariaLabel="Time range preset"
          placeholder="Range presets"
          value=""
          options={TIME_PRESETS.map(({ id, label }) => ({ value: id, label }))}
          onChange={(id) => {
            const preset = TIME_PRESETS.find((each) => each.id === id);
            if (preset) onRangeChange(presetRange(preset.durationMs));
          }}
          triggerClassName="px-2.5 text-[12px]"
        />

        <Button
          type="button"
          size="xs"
          onClick={openCustom}
          aria-label="Custom time range"
          title={exactRange}
          className="h-8 font-mono text-[11.5px]"
        >
          <Calendar size={13} aria-hidden="true" />
          <span className="max-w-[260px] truncate">{exactRange}</span>
        </Button>

        {canResetRange && onResetRange && (
          <Button type="button" size="xs" onClick={onResetRange} className="h-8">
            <RotateCcw size={13} aria-hidden="true" />
            Reset zoom
          </Button>
        )}

        <Button
          type="button"
          size="xs"
          aria-label={`Timezone ${timeZone.toUpperCase()}`}
          onClick={() => onTimeZoneChange(timeZone === 'utc' ? 'local' : 'utc')}
          className="h-8 font-mono text-[11px]"
        >
          <Clock size={12} aria-hidden="true" />
          {timeZone === 'utc' ? 'UTC' : 'Local'}
        </Button>
      </div>

      {liveControls}

      {shareTarget && (
        <InvestigationLinks
          tenantKey={tenantKey}
          range={range}
          timeZone={timeZone}
          shareTarget={shareTarget}
          shareDisabledReason={shareDisabledReason}
          openInQuery={openInQuery}
        />
      )}

      {customRange}
    </div>
  );
}

/** The value `text` spells for `valueType`, or undefined when it spells none. */
function parseScalar(text: string, valueType: ScalarType): QueryParam | undefined {
  if (valueType === 'string') return text;
  if (valueType === 'boolean') return text === 'true' ? true : text === 'false' ? false : undefined;
  if (text.trim() === '') return undefined;
  const value = Number(text);
  const valid = valueType === 'integer' ? Number.isSafeInteger(value) : Number.isFinite(value);
  return valid ? value : undefined;
}

/**
 * One declared variable. Until the user selects a value the declared default
 * applies, so a selected `false`, `0` or empty text stays distinct from none.
 */
export function VariableControl({
  name,
  valueType,
  defaultValue,
  value,
  onCommit,
}: {
  readonly name: string;
  readonly valueType: ScalarType;
  readonly defaultValue: QueryParam | undefined;
  readonly value: QueryParam | undefined;
  readonly onCommit: (next: QueryParam | undefined) => void;
}) {
  const [draft, setDraft] = useState<string | null>(null);
  const fallback = defaultValue ?? null;
  const placeholder = fallback === null ? 'Required' : `Default ${JSON.stringify(fallback)}`;
  const text = draft ?? (value === undefined || value === null ? '' : String(value));
  const invalid = draft !== null && draft !== '' && parseScalar(draft, valueType) === undefined;

  function commit() {
    if (draft === null || invalid) return;
    const next = parseScalar(draft, valueType);
    setDraft(null);
    if (next !== value) onCommit(next);
  }

  return (
    <div className="inline-flex items-center gap-1.5 text-[12px]">
      {valueType === 'boolean' ? (
        <>
          <span className="font-mono text-[var(--muted)]">{name}</span>
          <SelectMenu
            ariaLabel={name}
            value={value === undefined || value === null ? '' : String(value)}
            options={[
              { value: '', label: placeholder },
              { value: 'true', label: 'true' },
              { value: 'false', label: 'false' },
            ]}
            onChange={(next) => onCommit(parseScalar(next, valueType))}
            triggerClassName="px-2.5 text-[12px]"
          />
        </>
      ) : (
        <label className="inline-flex items-center gap-1.5">
          <span className="font-mono text-[var(--muted)]">{name}</span>
          <Input
            value={text}
            placeholder={value === undefined ? placeholder : '""'}
            inputMode={valueType === 'string' ? undefined : 'decimal'}
            aria-invalid={invalid || undefined}
            title={invalid ? `Enter ${valueType === 'integer' ? 'a whole number' : 'a number'}` : undefined}
            onChange={(event) => setDraft(event.currentTarget.value)}
            onBlur={commit}
            onKeyDown={(event) => {
              if (event.key === 'Enter') commit();
              if (event.key === 'Escape') setDraft(null);
            }}
            className="w-[150px] font-mono text-[12px]"
          />
        </label>
      )}
      {value !== undefined && valueType !== 'boolean' && (
        <Button
          type="button"
          size="xs"
          variant="ghost"
          aria-label={`Clear ${name}`}
          onClick={() => {
            setDraft(null);
            onCommit(undefined);
          }}
        >
          Clear
        </Button>
      )}
    </div>
  );
}
