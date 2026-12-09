/**
 * The investigation ranges an exact Model page's links keep. The page reads
 * no telemetry or results itself: Observe and Verify read them under their
 * own budgets when the reader follows a link, over these resolved bounds.
 */
import { resolveRange, type AbsoluteRange } from 'wyrd-ai-ui/loaders';

/** How far back a Model's Observe link looks for the records naming it. */
export const OBSERVE_WINDOW = '6h';
/** How far back a Model's Verify link looks: scheduled drift runs as rarely as daily. */
export const VERIFY_WINDOW = '30d';

/** The resolved bounds of a Model's Observe and Verify links. */
export interface SubjectRanges {
  readonly observe: AbsoluteRange;
  readonly verify: AbsoluteRange;
}

/** Resolve a Model's investigation ranges once, at load, so the rendered links keep the same bounds. */
export function subjectRanges(): SubjectRanges {
  return { observe: resolveRange({ last: OBSERVE_WINDOW }), verify: resolveRange({ last: VERIFY_WINDOW }) };
}
