// Mock data only: a team-authored code review Verifier and its recorded executions. The pipeline (eight find-only
// sweeps, a critic, consensus of at least three sweeps) is this sample's authored policy, not engine or UI semantics.
// Report envelopes follow the existing `code_review` v1 shape; nothing here defines a new schema.
import { I, T } from './data.js';

export const CODE_REVIEW = {
  name: 'code-review', version: '1.0.0',
  description: 'A pull request gets one code review report: eight find-only sweeps propose candidates, an independent critic tests each one, and only candidates at least three sweeps found and the critic upheld reach the report.',
  inputs: {
    change: { kind: 'directory', sub: 'PR checkout at head' },
    pull_request: { kind: 'json', sub: 'title, body, base, head' },
  },
  steps: {
    pr: { kind: 'extract', ref: 'extractor: pull_request', deps: ['change', 'pull_request'], reqs: [],
      desc: 'Extract the pinned pull request: its comparison, every changed file with its exact source, and the selected surrounding context every later stage reads.' },
    sweep: { kind: 'agent', ref: 'find-only-sweep@1.0.0', deps: ['pr'], fanout: '{ count: 8 }', reqs: [],
      desc: 'Eight independent find-only sweeps each propose candidate defects. A sweep neither judges nor fixes.' },
    critic: { kind: 'agent', ref: 'review-critic@1.0.0', deps: ['pr', 'sweep'], reqs: [],
      desc: 'An independent critic tests every candidate against the retained source and upholds or refutes it.' },
    consensus: { kind: 'code', ref: 'python consensus(min_sweeps=3)', deps: ['sweep', 'critic'], reqs: [],
      desc: 'Keep a candidate only when at least three distinct sweeps found it and the critic upheld it.' },
    report: { kind: 'code', ref: 'python to_code_review()', deps: ['consensus'], reqs: [],
      desc: 'Write the one code_review report from the kept candidates.' },
  },
  reqs: {
    'acceptable-review': { kind: 'code', reads: 'report', desc: 'The review is complete and has no critical or high finding',
      check: 'python acceptable_review(steps.report.output)' },
  },
  after: ['acceptable-review'],
  deps: [['change', 'pr'], ['pull_request', 'pr'], ['pr', 'sweep', 'source'], ['pr', 'critic'], ['sweep', 'critic', 'candidates'],
    ['sweep', 'consensus'], ['critic', 'consensus', 'decisions'], ['consensus', 'report', 'kept'], ['report', 'acceptable-review']],
};

/* ---------- Retained source (synthetic extraction evidence; the report schema holds no source) ---------- */

const RETRY_PY = `"""Retry refund webhooks with exponential backoff."""
from refunds import settings
MAX_ATTEMPTS = settings.WEBHOOK_MAX_ATTEMPTS
BASE_DELAY_S = 2
# Delay doubles after each failed attempt.
# Every merchant shares the same schedule.

def deliver(client, event):
    attempt = 0
    while True:
        response = client.post(event.url, event.body)
        if response.ok:
            return response
        if attempt < MAX_ATTEMPTS:
            attempt += 1
            continue_after(attempt)
            continue
        raise DeliveryFailed(event.id, response.status)

def continue_after(attempt):
    delay = BASE_DELAY_S * 2 ** attempt
    sleep(delay)
`;
const CLIENT_PY = `import httpx

class WebhookClient:
    def __init__(self, timeout_s=30):
        self.http = httpx.Client(timeout=timeout_s)

    def post(self, url, body):
        # 4xx responses are permanent: the merchant rejected the event.
        return self.http.post(url, json=body)

    def merchant(self, db, merchant_id):
        return db.one("select * from merchants where id = %s", (merchant_id,))
`;
const BASE_SHA = 'e3b0c44298fc1c149afbf4c8996fb92427ae41e4';
const blob = (t) => Array.from({ length: 40 }, (_, k) => ((t.charCodeAt(k % t.length) * (k + 3)) % 16).toString(16)).join('');
const plus = (t) => t.replace(/\n$/, '').split('\n');

/**
 * The ordinary output of `extract` with `extractor: pull_request` (crates/wyrd/wyrd-server/src/components/github/
 * extraction/output.rs): the pinned PR, the review comparison, the changed files with exact source, and the
 * code-review library's selected context. retry.py is new in this PR; client.py is unchanged and is retained only as a
 * context span. The context is abridged to `head` and `spans`, the parts anchor placement reads.
 */
function extraction({ pr, title, head, sha }) {
  const lines = plus(RETRY_PY);
  const changes = { base: BASE_SHA, head: sha, files: [
    { path: 'webhooks/retry.py', previous_path: null, status: 'added', before: null,
      after: { kind: 'text', blob: blob(RETRY_PY), text: RETRY_PY },
      hunks: [{ old_start: 0, old_lines: 0, new_start: 1, new_lines: lines.length, patch: `@@ -0,0 +1,${lines.length} @@\n${lines.map((l) => `+${l}`).join('\n')}` }] },
  ] };
  return {
    format: 'pull_request',
    pr: { repository: { card: { kind: 'Repository', name: 'refund-worker', version: '2.0.0' }, host: 'github.com', repository_id: '725118640' },
      number: pr, url: `https://github.com/acme/refund-worker/pull/${pr}`, title, body: '', state: 'open', draft: false,
      base: { ref: 'main', sha: BASE_SHA }, head: { repository_id: '725118640', ref: `review-${head}`, sha }, merge_base: BASE_SHA },
    review: { mode: 'full', comparison_base: BASE_SHA, previous: null, fallback_reason: 'first_review', full_pr: changes },
    changes,
    context: { format_version: 1, head: sha, spans: [{ path: 'webhooks/client.py', start: 1, end: plus(CLIENT_PY).length, text: CLIENT_PY }] },
  };
}

/**
 * Source resolution as the proposed server projection would return it: where an anchor lands in the retained
 * extraction (a JSON pointer into `steps.pr.output` plus the line that text starts at), or the anchor problem.
 * Mirrors the order of presentation.rs `Source::retained`/`place` for this sample's shapes only (head-side text of
 * added/modified files and context spans); base sides, renames and the library's full context rules are not modelled.
 */
export function resolveAnchor(x, a) {
  const ex = x.steps.pr?.value?.state === 'captured' ? x.steps.pr.value.content : null;
  if (!ex) return { problem: 'anchor_source_unavailable' };
  const held = [
    ...ex.review.full_pr.files.map((f, k) => ({ commit: ex.review.full_pr.head, path: f.path, side: f.after, pointer: `/review/full_pr/files/${k}/after/text`, first: 1, hunks: f.hunks })),
    ...ex.context.spans.map((sp, k) => ({ commit: ex.context.head, path: sp.path, side: { kind: 'text', text: sp.text }, pointer: `/context/spans/${k}/text`, first: sp.start, last: sp.end, hunks: [] })),
  ];
  const ORDER = ['anchor_commit_mismatch', 'anchor_path_unknown', 'anchor_source_unavailable', 'anchor_out_of_range'];
  let problem = 'anchor_commit_mismatch';
  for (const h of held) {
    if (h.commit !== a.commit) continue;
    let reason;
    if (h.path !== a.path) reason = 'anchor_path_unknown';
    else if (h.side?.kind !== 'text') reason = 'anchor_source_unavailable';
    else {
      const last = h.last ?? h.first + plus(h.side.text).length - 1;
      if (a.start_line < h.first || a.end_line > last) reason = 'anchor_out_of_range';
      else {
        const inline = h.hunks.some((g) => g.new_lines > 0 && a.start_line >= g.new_start && a.end_line < g.new_start + g.new_lines);
        return { pointer: h.pointer, first: h.first, last, placement: inline ? 'changed line' : 'context' };
      }
    }
    if (ORDER.indexOf(reason) > ORDER.indexOf(problem)) problem = reason;
  }
  return { problem };
}
/**
 * Where the server's COMMENT review presentation would put one finding (simulated; mirrors presentation.rs
 * render_findings): an anchor the source does not hold keeps the finding in the Check summary with that problem;
 * otherwise the suggested edit's location, else the first location, inside a head-side diff hunk becomes an inline
 * comment, carrying the suggestion when there is one; any other finding stays in the Check summary. Every finding
 * also gets a Check summary line. This is what delivery prepares, not a record of what GitHub accepted.
 */
export function githubPlacement(x, f) {
  const edit = f.remediation?.suggested_edit;
  for (const a of [...f.locations, ...f.evidence, ...(edit ? [edit.location] : [])]) {
    const { problem } = resolveAnchor(x, a);
    if (problem) return { where: 'summary', problem };
  }
  const anchor = edit?.location ?? f.locations[0];
  if (anchor && resolveAnchor(x, anchor).placement === 'changed line') return { where: 'inline', anchor, suggestion: !!edit };
  return { where: 'summary', anchor };
}
/** The text at a JSON pointer of the extraction a resolution references. */
export const textAt = (x, pointer) => pointer.split('/').slice(1).reduce((o, k) => o?.[k], x.steps.pr.value.content);

/* ---------- Pipeline analysis, generated from one candidate table so every stage agrees ---------- */

const FOCI = ['error handling', 'concurrency', 'resource limits', 'security', 'API contracts', 'idempotency', 'configuration', 'tests'];
const cap = (content) => ({ state: 'captured', content });

/** Candidate table → the ordinary values of sweep (one per item), critic and consensus. */
function pipeline(cands) {
  const sweeps = FOCI.map((focus, k) => ({
    sweep: k, focus,
    candidates: cands.filter((c) => c.sweeps.includes(k)).map((c) => ({ key: c.key, path: c.path, start_line: c.s, end_line: c.e, claim: c.claim })),
  }));
  const critic = { decisions: cands.map((c) => ({ candidate: c.key, decision: c.critic, reason: c.why })) };
  const kept = cands.filter((c) => c.sweeps.length >= 3 && c.critic === 'upheld');
  const consensus = {
    rule: { min_distinct_sweeps: 3, critic: 'upheld' },
    kept: kept.map((c) => ({ candidate: c.key, finding: c.finding, sweeps: c.sweeps })),
    rejected: cands.filter((c) => !kept.includes(c)).map((c) => ({
      candidate: c.key, claim: c.claim, sweeps: c.sweeps, critic: c.critic,
      reason: [c.sweeps.length < 3 && `found by ${c.sweeps.length} of 8 sweeps; needs 3`, c.critic !== 'upheld' && `critic ${c.critic}: ${c.why}`].filter(Boolean).join('; '),
    })),
  };
  return { sweeps, critic, consensus };
}

const K = {
  loop: { key: 'K1', path: 'webhooks/retry.py', s: 14, e: 17, claim: 'A permanent 4xx response is retried until MAX_ATTEMPTS.',
    critic: 'upheld', why: 'client.py:8 says 4xx is permanent, yet deliver() retries every non-ok response.' },
  jitter: { key: 'K2', path: 'webhooks/retry.py', s: 21, e: 21, claim: 'Backoff has no jitter.',
    critic: 'upheld', why: 'The delay is a pure function of the attempt; line 6 says every merchant shares it.' },
  config: { key: 'K3', path: 'webhooks/retry.py', s: 3, e: 3, claim: 'MAX_ATTEMPTS has no documented default.',
    critic: 'upheld', why: 'The default lives in refunds/settings.py, which this change does not show.' },
  timeout: { key: 'K4', path: 'webhooks/client.py', s: 4, e: 5, claim: 'A 30 s timeout is long for a webhook.',
    critic: 'upheld', why: 'True, but a policy choice rather than a defect.' },
  sqli: { key: 'K5', path: 'webhooks/client.py', s: 11, e: 12, claim: 'SQL injection in the merchant lookup.',
    critic: 'refuted', why: 'The query binds merchant_id as a parameter (client.py:12); nothing is interpolated.' },
  secret: { key: 'K6', path: 'webhooks/client.py', s: 7, e: 9, claim: 'The webhook body may log the signing secret.',
    critic: 'refuted', why: 'Nothing in the change logs the body or reads a secret.' },
  imports: { key: 'K7', path: 'webhooks/retry.py', s: 22, e: 22, claim: 'sleep and DeliveryFailed are used but never imported.',
    critic: 'upheld', why: 'retry.py imports only settings (line 2); the first failed response raises NameError in continue_after().' },
};

/* ---------- Reports (code_review v1) ---------- */

const F = (id, severity, confidence, title, explanation, locations, evidence, remediation) =>
  ({ id, severity, confidence, title, explanation, locations, evidence, remediation });
const A = (sha, path, start_line, end_line = start_line) => ({ path, commit: sha, start_line, end_line });
const envelope = (summary, complete, limitations, findings) => ({ format: 'code_review', version: 1, summary, coverage: { complete, limitations }, findings });

const criticalAt = (sha) => F('F4', 'critical', 'high', 'sleep and DeliveryFailed are never imported, so the first failed delivery crashes',
  'retry.py imports only settings. The first response that is not ok calls continue_after(), whose sleep() raises NameError; the final attempt would raise NameError on DeliveryFailed. Instead of retrying, the worker crashes on every failed delivery.',
  [A(sha, 'webhooks/retry.py', 22), A(sha, 'webhooks/retry.py', 18)], [A(sha, 'webhooks/retry.py', 1, 2)],
  { explanation: 'Import both names next to settings.',
    suggested_edit: { location: A(sha, 'webhooks/retry.py', 2), replacement: 'from time import sleep\nfrom refunds import settings\nfrom refunds.errors import DeliveryFailed' } });

function findingsAt(sha) {
  return [
    F('F1', 'high', 'high', 'A permanent 4xx rejection is retried until MAX_ATTEMPTS',
      'deliver() retries every response that is not ok. A merchant that rejects an event with 400 or 410 is called again up to MAX_ATTEMPTS times, each after a longer delay, and the worker stays busy for the whole schedule. The client already documents 4xx as permanent.',
      [A(sha, 'webhooks/retry.py', 14, 17)], [A(sha, 'webhooks/client.py', 8, 9)],
      { explanation: 'Stop on a 4xx response and raise at once; keep retrying only 5xx and transport errors.',
        suggested_edit: { location: A(sha, 'webhooks/retry.py', 14, 17),
          replacement: '        if 400 <= response.status < 500:\n            raise DeliveryFailed(event.id, response.status)\n        if attempt < MAX_ATTEMPTS:\n            attempt += 1\n            continue_after(attempt)\n            continue' } }),
    F('F2', 'medium', 'medium', 'Backoff without jitter synchronizes retries across merchants',
      'Every failed delivery waits exactly BASE_DELAY_S * 2 ** attempt. After a provider outage all queued events retry at the same instants, which can trip the merchant\'s rate limit again.',
      [A(sha, 'webhooks/retry.py', 21)], [A(sha, 'webhooks/retry.py', 5, 6)],
      { explanation: 'Add full jitter so each retry waits a random time up to the exponential bound.',
        suggested_edit: { location: A(sha, 'webhooks/retry.py', 21), replacement: '    delay = random.uniform(0, BASE_DELAY_S * 2 ** attempt)' } }),
    F('F3', 'low', 'low', 'MAX_ATTEMPTS default is not visible in this change',
      'The retry bound comes from settings.WEBHOOK_MAX_ATTEMPTS. Reviewers cannot see its default from this change, so the total retry time is unknown. Markup in a finding such as <img src=x onerror="alert(3)"> is shown as text.',
      [A(sha, 'webhooks/retry.py', 3)], [A(sha, 'refunds/settings.py', 40, 42)],
      { explanation: 'State the default and the resulting worst-case delivery time next to the constant.', suggested_edit: null }),
  ];
}

/* ---------- Executions ---------- */

const SUBJECT = (pr, title, head, set) => ({ def: 'code-review@1.0.0', card: 'refund-worker', service: null, run: null, session: null,
  repo: 'acme/refund-worker', pr, title, head, set, policy: '2.0.0' });
const fullSha = (head) => head.padEnd(40, head.split('').reverse().join('')).slice(0, 40);

/**
 * One recorded code-review execution. `report` is the report step's ordinary value (an envelope, or `uncaptured`);
 * `criticEnvelope` makes the critic also return an envelope, which makes report selection ambiguous.
 */
function codeReview({ id, at, pr, title, head, set, cands, report, criticEnvelope, verdict, judged, delivery }) {
  const sha = fullSha(head);
  const { sweeps, critic, consensus } = pipeline(cands);
  const sweepInst = sweeps.flatMap((v, k) => k === 5
    ? [I(5, null, 1, 'failed', 'Agent call timed out after 300 s; the step retried this item.'), I(5, null, 2, 'succeeded', null)]
    : [I(k, null, 1, 'succeeded', null)]);
  const ok = (value, outs = []) => ({ action: 'succeeded', disposition: 'none', inst: [I(null, null, 1, 'succeeded', null, outs)], value });
  const reportEnvelope = typeof report === 'function' ? report(sha) : null;
  return {
    id, at, status: 'completed', verdict, sha, ...SUBJECT(pr, title, head, set),
    steps: {
      pr: ok(cap(extraction({ pr, title, head, sha }))),
      sweep: { action: 'succeeded', disposition: 'none', inst: sweepInst, value: cap(sweeps) },
      critic: ok(cap(criticEnvelope ? { ...envelope('Critic summary of the candidates it upheld.', true, [], []), decisions: critic.decisions } : critic)),
      consensus: ok(cap(consensus)),
      report: ok(reportEnvelope ? cap(reportEnvelope) : { state: 'uncaptured' }),
    },
    reqs: { 'acceptable-review': judged },
    delivery,
  };
}

const MAIN = [{ ...K.imports, sweeps: [0, 1, 3, 4, 6], finding: 'F4' }, { ...K.loop, sweeps: [0, 2, 3, 6, 7], finding: 'F1' }, { ...K.jitter, sweeps: [1, 4, 5], finding: 'F2' },
  { ...K.config, sweeps: [0, 5, 6], finding: 'F3' }, { ...K.timeout, sweeps: [2] }, { ...K.sqli, sweeps: [1, 3, 4, 7] }, { ...K.secret, sweeps: [5] }];
const CLEAN = [{ ...K.timeout, sweeps: [2, 6] }, { ...K.sqli, sweeps: [3, 7, 1] }];
const PARTIAL = [{ ...K.config, sweeps: [0, 5, 6], finding: 'F1' }, { ...K.timeout, sweeps: [2] }];
const TITLE_57 = 'Retry refund webhooks with backoff';
const TITLE_58 = 'Normalize refund currency codes';
const passedReq = (reason) => ({ outcome: 'passed', reason, actual: 'acceptable' });

export const CODE_REVIEW_EXECUTIONS = [
  codeReview({ id: 'exe-c0de5701', at: T(12, 4, 10), pr: 57, title: TITLE_57, head: '1a2b3c4', set: 'rs-57-1', cands: CLEAN, verdict: 'passed',
    report: (sha) => envelope('The change adds exponential backoff to webhook delivery. No sweep candidate met the consensus rule; nothing is reported.', true, [], []),
    judged: passedReq('Coverage is complete and the report has no critical or high finding.'),
    delivery: { status: 'delivered', problems: [] } }),
  codeReview({ id: 'exe-c0de5702', at: T(12, 51, 33), pr: 57, title: TITLE_57, head: '5d6e7f8', set: 'rs-57-2', cands: PARTIAL, verdict: 'inconclusive',
    report: (sha) => envelope('Partial review of the retry change. One low finding; the legacy delivery path was not reviewed.', false,
      ['webhooks/legacy.py (2,400 lines) exceeded the sweep context budget and was not reviewed.', 'refunds/settings.py was not retained, so configuration defaults could not be checked.'],
      [{ ...findingsAt(sha)[2], id: 'F1' }]),
    judged: { outcome: 'inconclusive', reason: 'steps.report.output.coverage.complete is false; an incomplete review is inconclusive.', actual: 'incomplete' },
    delivery: { status: 'failed', reason: 'github_unavailable', problems: [] } }),
  codeReview({ id: 'exe-c0de5703', at: T(13, 58, 2), pr: 57, title: TITLE_57, head: '9a8b7c6', set: 'rs-57-3', cands: MAIN, verdict: 'failed',
    report: (sha) => envelope('The change adds exponential backoff to webhook delivery. Two names it calls are never imported, so a failed delivery crashes; it also retries permanent 4xx rejections and has no jitter, and one configuration default is not visible.', true, [], [criticalAt(sha), ...findingsAt(sha)]),
    judged: { outcome: 'failed', reason: 'The report has 1 critical and 1 high finding: F4 webhooks/retry.py:22, F1 webhooks/retry.py:14–17.', actual: '1 critical (F4), 1 high (F1)' },
    delivery: { status: 'delivered', problems: [{ finding: 'F3', reason: 'anchor_path_unknown' }] } }),
  codeReview({ id: 'exe-c0de5801', at: T(11, 12, 40), pr: 58, title: TITLE_58, head: '0f1e2d3', set: 'rs-58-1', cands: MAIN, verdict: 'inconclusive',
    // The report step wrote a short commit, so the envelope is not a usable report.
    report: (sha) => { const r = envelope('Draft report.', true, [], findingsAt(sha).slice(0, 1)); r.findings[0].locations[0].commit = '0f1e2d3'; return r; },
    judged: { outcome: 'inconclusive', reason: 'steps.report.output is not a usable code_review report (anchor_commit_invalid), so it cannot be judged.', actual: 'no usable report' },
    delivery: { status: 'delivered', reason: 'report_invalid', problems: [] } }),
  codeReview({ id: 'exe-c0de5802', at: T(11, 40, 5), pr: 58, title: TITLE_58, head: '0f1e2d3', set: 'rs-58-2', cands: CLEAN, criticEnvelope: true, verdict: 'passed',
    report: () => envelope('Currency codes are normalized before lookup. Nothing is reported.', true, [], []),
    judged: passedReq('steps.report.output has complete coverage and no critical or high finding.'),
    delivery: { status: 'delivered', reason: 'report_ambiguous', problems: [] } }),
  codeReview({ id: 'exe-c0de5803', at: T(12, 20, 51), pr: 58, title: TITLE_58, head: '4c5b6a7', set: 'rs-58-3', cands: CLEAN, report: 'uncaptured', verdict: 'passed',
    judged: passedReq('Judged on the server from steps.report.output; the value itself was not captured in the completed record.'),
    delivery: { status: 'delivered', problems: [] } }),
];

export const CODE_REVIEW_SETS = [
  { id: 'rs-57-3', card: 'refund-worker', policy: '2.0.0', pr: 57, title: TITLE_57, head: '9a8b7c6', occurrence: 'new head', at: T(13, 58, 0), members: ['exe-c0de5703'] },
  { id: 'rs-57-2', card: 'refund-worker', policy: '2.0.0', pr: 57, title: TITLE_57, head: '5d6e7f8', occurrence: 'new head', at: T(12, 51, 30), members: ['exe-c0de5702'] },
  { id: 'rs-57-1', card: 'refund-worker', policy: '2.0.0', pr: 57, title: TITLE_57, head: '1a2b3c4', occurrence: 'opened', at: T(12, 4, 8), members: ['exe-c0de5701'] },
  { id: 'rs-58-3', card: 'refund-worker', policy: '2.0.0', pr: 58, title: TITLE_58, head: '4c5b6a7', occurrence: 'new head', at: T(12, 20, 49), members: ['exe-c0de5803'] },
  { id: 'rs-58-2', card: 'refund-worker', policy: '2.0.0', pr: 58, title: TITLE_58, head: '0f1e2d3', occurrence: 'fresh review', at: T(11, 40, 3),
    note: 'A fresh review was requested in Wyrd after rs-58-1 showed no report. Same head, new review set.', members: ['exe-c0de5802'] },
  { id: 'rs-58-1', card: 'refund-worker', policy: '2.0.0', pr: 58, title: TITLE_58, head: '0f1e2d3', occurrence: 'opened', at: T(11, 12, 38), members: ['exe-c0de5801'] },
];

export const CODE_REVIEW_REPO = { card: 'refund-worker', full: 'acme/refund-worker', id: '725118640', access: true, selected: '2.0.0',
  desc: 'Refund webhook worker. Pull requests run the team-authored code-review workflow.',
  versions: { '2.0.0': { uid: '01a3c7e2…5b19', registered: '2026-11-06 10:02', verifiers: [['code-review', '1.0.0']] } } };

/* ---------- Report selection (simulated server: mirrors select_report and the report's own validation) ---------- */

const HEX = /^([0-9a-f]{40}|[0-9a-f]{64})$/;
function problemOf(r) {
  if (r.version !== 1 || typeof r.summary !== 'string' || !r.coverage || !Array.isArray(r.findings)) return { reason: 'report_malformed' };
  const seen = new Set();
  for (const f of r.findings) {
    if (!f.id) return { reason: 'finding_id_empty' };
    if (seen.has(f.id)) return { reason: 'finding_id_duplicate', finding: f.id };
    seen.add(f.id);
    for (const a of [...f.locations, ...f.evidence, ...(f.remediation?.suggested_edit ? [f.remediation.suggested_edit.location] : [])]) {
      if (!HEX.test(a.commit)) return { reason: 'anchor_commit_invalid', finding: f.id, detail: `commit ${a.commit}` };
      if (a.end_line < a.start_line) return { reason: 'anchor_range_invalid', finding: f.id };
    }
  }
  return null;
}

/**
 * The report one settled execution holds, as the server would return it: `none`, `one`, `invalid` or `ambiguous`,
 * plus `uncaptured` when a succeeded step's value is absent from the completed record, so the answer is unknown.
 * Returns null for samples whose steps carry no completed-value record.
 */
export function selectReport(x, def) {
  if (!Object.values(x.steps).some((s) => s.value)) return null;
  const found = [];
  const missing = [];
  for (const id of Object.keys(def.steps)) {
    const s = x.steps[id];
    if (s.action !== 'succeeded' || !s.value) continue;
    if (s.value.state !== 'captured') { missing.push(id); continue; }
    const items = def.steps[id].fanout && Array.isArray(s.value.content) ? s.value.content.map((v, item) => [v, item]) : [[s.value.content, null]];
    for (const [v, item] of items) if (v && typeof v === 'object' && v.format === 'code_review') found.push({ step: id, item, report: v });
  }
  if (found.length > 1) return { kind: 'ambiguous', sources: found.map(({ step, item }) => ({ step, item })) };
  if (found.length === 1) {
    const [{ step, item, report }] = found;
    const problem = problemOf(report);
    return problem ? { kind: 'invalid', source: { step, item }, problem } : { kind: 'one', source: { step, item }, report };
  }
  return missing.length ? { kind: 'uncaptured', steps: missing } : { kind: 'none' };
}

/* ---------- Wording shared by the step value tab and the report reader ---------- */

export const DETAILS_NOTE = {
  loading: 'Reading completed details…',
  refused: 'Reading completed step values needs the details permission for this Repository. Status, verdict, requirements and the graph stay readable.',
  unavailable: 'Completed details are unavailable right now: the server could not read retained step values. Nothing is inferred from their absence.',
};
export const NO_VALUE = 'No captured value is available for this step. The completed record holds none and does not say why; that does not mean the step returned nothing.';
/** Finding severity: glyph, word and the class that picks its dedicated hue; the badge treatment is shared. It is never a verdict. */
export const SEVERITY = { critical: ['■', 'critical', 'sev-critical'], high: ['▲', 'high', 'sev-high'], medium: ['◆', 'medium', 'sev-medium'], low: ['○', 'low', 'sev-low'] };
export const DELIVERY = { pending: ['◷', 'pending', 'c-muted'], delivered: ['✓', 'delivered', 'c-ok'], skipped: ['–', 'skipped', 'c-muted'], failed: ['✕', 'failed', 'c-danger'] };
export const DELIVERY_REASON = {
  superseded: 'A newer source of the pull request, or its close, superseded this execution. Nothing is written again.',
  access_removed: 'The GitHub App lost access to the repository. Nothing is written again.',
  github_refused: 'GitHub refused a Check or review write; retrying cannot help.',
  github_unavailable: 'GitHub stayed unavailable or rate limited through every retry. The report content in Wyrd is unchanged.',
  report_ambiguous: 'More than one step value is a code_review report, so the Check shows none and names them.',
  report_invalid: 'The one code_review report is not usable, so the Check shows none and names the problem.',
};
export const ANCHOR_REASON = {
  anchor_commit_mismatch: 'the anchor names another commit than the reviewed one',
  anchor_path_unknown: 'the reviewed change holds no file at this path',
  anchor_source_unavailable: 'the file\'s source was not retained, so no line could be checked',
  anchor_out_of_range: 'the lines lie beyond the file',
};
