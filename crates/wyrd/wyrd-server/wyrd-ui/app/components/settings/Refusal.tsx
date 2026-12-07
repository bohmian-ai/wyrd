import { AccessRequest } from '~/components/AccessRequest';
import type { ShownProblem } from '~/components/observe/Console';
import { Notice } from '~/components/ui/primitives';

/**
 * A Settings section the server would not load: a refusal names who may do
 * this and offers an access request; anything else is the server's safe
 * problem. `action` is what the section lets an administrator do, in plain words.
 */
export function Refusal({ problem, action }: { problem: ShownProblem | null; action: string }) {
  if (problem?.status === 403)
    return (
      <Notice tone="warn" title={`You can't ${action.toLowerCase()} in this workspace`} detail="This is for workspace administrators. Ask one to grant what you need." code={problem.code}>
        <AccessRequest action={action} />
      </Notice>
    );
  return <Notice tone="danger" title="This section is unavailable" detail={problem?.remediation ?? 'Please try again later.'} code={problem?.code} />;
}
