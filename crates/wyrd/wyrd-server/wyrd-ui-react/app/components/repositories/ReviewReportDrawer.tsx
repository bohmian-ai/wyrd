/**
 * One member execution's review report, read on demand beside the pull
 * request's reviews. Opening it issues the execution page's own read once;
 * the report is read-only here, and feedback is given on the execution page.
 */
import { useEffect, useState } from 'react';
import { Link, useFetcher, useNavigate } from 'react-router';
import type { loader as executionLoader } from '~/routes/tenant-verify-execution';
import { Drawer, EmptyState, Notice } from '~/components/ui/primitives';
import { CodeReviewReport } from '~/components/verify/CodeReviewReport';
import { CONTROL, ProblemNotice } from './parts';

export function ReviewReportDrawer({
  title,
  execution,
  report,
  onClose,
}: {
  title: string;
  /** The execution page, which is also the base of its on-demand reads. */
  execution: string;
  /** The execution page opened on its review report. */
  report: string;
  onClose: () => void;
}) {
  const { load, data } = useFetcher<typeof executionLoader>();
  const navigate = useNavigate();
  const [finding, setFinding] = useState<string>();
  useEffect(() => void load(execution), [load, execution]);

  const read = data?.result?.state === 'populated' ? data.result.data : undefined;
  const details = read?.details?.state === 'populated' ? read.details.data : undefined;
  const refused = data?.problem ?? (data?.result && 'problem' in data.result ? data.result.problem : undefined) ?? (read?.details && 'problem' in read.details ? read.details.problem : undefined);

  return (
    <Drawer
      open
      onOpenChange={(open) => !open && onClose()}
      title="Review report"
      subtitle={title}
      className="w-[min(1100px,94vw)]"
      footer={
        <Link to={report} className={CONTROL}>
          Open on the execution page
        </Link>
      }
    >
      {!data ? (
        <EmptyState title="Loading the review report" />
      ) : refused ? (
        <ProblemNotice problem={refused} />
      ) : details ? (
        <div className="wyrd-verify">
          <CodeReviewReport
            base={execution}
            details={details}
            finding={finding}
            onfinding={setFinding}
            onstep={(step) => void navigate(`${execution}?${new URLSearchParams({ tab: 'pipeline', node: `step:${step}` })}`)}
          />
        </div>
      ) : (
        <Notice tone="warn" title="No completed details to read" detail="This execution returned no completed details, so no report is shown here." />
      )}
    </Drawer>
  );
}
