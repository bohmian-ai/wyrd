#!/usr/bin/env python3
"""Reconcile required CI workflow jobs against the single effective plan.

Usage: verify_required_jobs.py role=result ...

Reads the effective plan from CI_PLAN (or CI_PLAN_FILE), retained per-attempt
plans from CI_PLANS_DIR, and the workflow run's paginated job attempts from
GitHub Actions via ci_report.fetch_run_and_jobs (or fixture files via
CI_ACTIONS_RUN_FILE / CI_ACTIONS_JOBS_PAGES_FILE for self-tests).

Fails closed on failed detection, missing/malformed/tampered/contradictory
plans, unselected or missing/skipped/failed/cancelled/unfinished required jobs,
incomplete or unavailable Actions listings, missing/invalid attempt metadata,
duplicate/ambiguous records in the same attempt, or missing continuity evidence
on partial reruns.
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path

from ci_plan import (
    PLAN_SCHEMA_VERSION,
    WORKFLOW_ROLES,
    CandidateRef,
    CiPlan,
    PlannedJob,
    PlanValidationError,
    SelectionSummary,
    compute_plan_digest,
)
from ci_report import (
    ActionsLookupError,
    JobRecord,
    ResolvedExecution,
    RunRecord,
    execution_identity,
    fetch_run_and_jobs,
    is_orphaned_carried_copy,
    parse_jobs_pages,
    resolve_execution_origins,
)

DETECT_CHANGES_JOB_NAME = "detect changes"
PLAN_ARTIFACT_DIR_RE = re.compile(r"^ci-plan-attempt-(\d+)$")
plan_digest = compute_plan_digest


class VerificationError(RuntimeError):
    """Raised when required CI job reconciliation fails."""


@dataclass(frozen=True)
class VerifiedJobOutcome:
    """One planned job reconciled to its authoritative execution attempt."""

    name: str
    role: str
    partition: str | None
    newest_attempt: int
    origin_attempt: int
    carried: bool


@dataclass(frozen=True)
class VerificationSummary:
    """Passing reconciliation summary."""

    plan: CiPlan
    run: RunRecord
    verified_jobs: tuple[VerifiedJobOutcome, ...]


def parse_plan(raw: object, *, context: str = "CI plan") -> CiPlan:
    """Validate a decoded JSON plan object and verify its digest and invariants."""
    try:
        return CiPlan.from_dict(raw, context=context)
    except PlanValidationError as error:
        raise VerificationError(str(error)) from error


def load_retained_plans(
    plans_dir: Path,
    *,
    expected_run_id: int | None,
    expected_event: str,
    expected_candidate: CandidateRef,
) -> dict[int, CiPlan]:
    """Load and validate all retained `ci-plan-attempt-<N>/plan.json` artifacts."""
    if not plans_dir.is_dir():
        raise VerificationError(
            f"retained CI plan evidence directory '{plans_dir}' is missing; a complete rerun is required"
        )
    retained: dict[int, CiPlan] = {}
    for entry in sorted(plans_dir.iterdir()):
        if not entry.is_dir():
            continue
        match = PLAN_ARTIFACT_DIR_RE.match(entry.name)
        if not match:
            continue
        attempt = int(match.group(1))
        plan_file = entry / "plan.json"
        if not plan_file.is_file():
            raise VerificationError(
                f"retained plan artifact '{entry.name}' is missing plan.json; a complete rerun is required"
            )
        try:
            raw = json.loads(plan_file.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as error:
            raise VerificationError(
                f"retained plan artifact '{entry.name}' is unreadable or malformed JSON: {error}"
            ) from error
        plan = parse_plan(raw, context=f"retained plan attempt {attempt}")
        if plan.plan_attempt != attempt:
            raise VerificationError(
                f"retained plan artifact '{entry.name}' declares plan_attempt={plan.plan_attempt}, "
                f"expected {attempt}"
            )
        if expected_run_id is not None and plan.run_id != expected_run_id:
            raise VerificationError(
                f"retained plan attempt {attempt} belongs to run {plan.run_id}, expected {expected_run_id}"
            )
        if plan.event != expected_event:
            raise VerificationError(
                f"retained plan attempt {attempt} has event '{plan.event}', expected '{expected_event}'"
            )
        if plan.candidate != expected_candidate:
            raise VerificationError(
                f"retained plan attempt {attempt} candidate {plan.candidate.to_dict()} does not match "
                f"current candidate {expected_candidate.to_dict()}; a complete rerun is required"
            )
        retained[attempt] = plan
    return retained


def _group_resolved_attempts(
    resolved_entries: Sequence[ResolvedExecution],
    name: str,
    label: str,
) -> dict[int, ResolvedExecution]:
    """Return {run_attempt: ResolvedExecution} for `name`, failing on same-attempt duplicates."""
    by_attempt: dict[int, ResolvedExecution] = {}
    for entry in resolved_entries:
        if entry.job.name != name:
            continue
        attempt = entry.job.run_attempt
        assert attempt is not None
        if attempt in by_attempt:
            raise VerificationError(
                f"ambiguous/duplicate job records for '{label}' in attempt {attempt}"
            )
        by_attempt[attempt] = entry
    return dict(sorted(by_attempt.items()))


def _verify_resolved_entry(
    entry: ResolvedExecution,
    *,
    label: str,
    effective_attempt: int,
    by_attempt: Mapping[int, ResolvedExecution],
) -> int:
    """Validate execution status and carried-copy continuity for a resolved entry."""
    job = entry.job
    attempt = job.run_attempt
    assert attempt is not None
    if job.status != "completed":
        raise VerificationError(
            f"required job '{label}' is unfinished in attempt {attempt} "
            f"(status={job.status or '<missing>'})"
        )
    if job.conclusion != "success":
        raise VerificationError(
            f"required job '{label}' did not succeed in attempt {attempt} "
            f"(conclusion={job.conclusion or '<missing>'})"
        )

    if effective_attempt > 1 and execution_identity(job) is None:
        raise VerificationError(
            f"cannot establish execution continuity for '{label}' in attempt {attempt}: "
            f"missing started_at/completed_at timestamps; a complete rerun is required"
        )
    if is_orphaned_carried_copy(entry):
        raise VerificationError(
            f"job '{label}' in attempt {attempt} started at {job.started_at} "
            f"before its attempt created_at {job.created_at}, indicating a carried copy "
            f"whose original attempt evidence is missing; a complete rerun is required"
        )

    origin = entry.origin
    origin_attempt = origin.run_attempt
    assert origin_attempt is not None
    if origin.status != "completed" or origin.conclusion != "success":
        raise VerificationError(
            f"required job '{label}' origin attempt {origin_attempt} did not succeed "
            f"(status={origin.status or '<missing>'}, "
            f"conclusion={origin.conclusion or '<missing>'})"
        )
    if attempt == effective_attempt and origin_attempt < attempt:
        later_execs = sorted(
            candidate.origin.run_attempt
            for candidate_attempt, candidate in by_attempt.items()
            if origin_attempt < candidate_attempt < attempt
            and candidate.origin.run_attempt is not None
            and candidate.origin.run_attempt > origin_attempt
        )
        if later_execs:
            raise VerificationError(
                f"carried result for '{label}' from attempt {origin_attempt} in attempt {attempt} "
                f"is superseded by newer execution in attempt {later_execs[-1]}; "
                f"a complete rerun is required"
            )
    return origin_attempt


def _detect_execution_attempts(
    resolved_entries: Sequence[ResolvedExecution],
    *,
    effective_attempt: int,
) -> list[int]:
    """Return sorted unique origin attempts where `detect changes` succeeded."""
    by_attempt = _group_resolved_attempts(
        resolved_entries, DETECT_CHANGES_JOB_NAME, DETECT_CHANGES_JOB_NAME
    )
    if not by_attempt:
        raise VerificationError(
            f"required job '{DETECT_CHANGES_JOB_NAME}' is missing from Actions job listing"
        )
    if effective_attempt not in by_attempt:
        raise VerificationError(
            f"required job '{DETECT_CHANGES_JOB_NAME}' is missing from current attempt "
            f"{effective_attempt}; older attempt records cannot satisfy attempt {effective_attempt}"
        )

    _verify_resolved_entry(
        by_attempt[effective_attempt],
        label=DETECT_CHANGES_JOB_NAME,
        effective_attempt=effective_attempt,
        by_attempt=by_attempt,
    )

    origins: set[int] = set()
    for entry in by_attempt.values():
        if entry.job.status != "completed" or entry.job.conclusion != "success":
            continue
        origin_attempt = _verify_resolved_entry(
            entry,
            label=DETECT_CHANGES_JOB_NAME,
            effective_attempt=effective_attempt,
            by_attempt=by_attempt,
        )
        origins.add(origin_attempt)
    return sorted(origins)


def _validate_pre_lookup(
    needs_results: Mapping[str, str],
    *,
    plan_raw: str,
    expected_run_id: int | None,
    current_attempt: int | None,
    expected_event: str,
    expected_tested_sha: str,
    expected_head_sha: str,
    verify_checkout: bool,
) -> CiPlan:
    """Validate detection status, plan integrity, candidate binding, and role results."""
    expected_keys = {"changes", *WORKFLOW_ROLES}
    unknown_keys = set(needs_results) - expected_keys
    if unknown_keys:
        raise VerificationError(f"unknown job result key(s): {', '.join(sorted(unknown_keys))}")

    changes_result = needs_results.get("changes", "")
    if changes_result != "success":
        raise VerificationError(
            f"detect changes did not succeed (result: {changes_result or '<missing>'})"
        )

    if not plan_raw or not plan_raw.strip():
        raise VerificationError("CI plan is missing")
    try:
        decoded_plan = json.loads(plan_raw)
    except json.JSONDecodeError as error:
        raise VerificationError(f"CI plan is malformed JSON: {error}") from error
    plan = parse_plan(decoded_plan, context="current CI plan")

    if expected_event and plan.event != expected_event:
        raise VerificationError(
            f"CI plan event '{plan.event}' does not match workflow event '{expected_event}'"
        )
    if expected_run_id is not None and plan.run_id != expected_run_id:
        raise VerificationError(
            f"CI plan run_id {plan.run_id!r} does not match current run_id {expected_run_id}"
        )
    if expected_tested_sha and plan.candidate.tested_sha != expected_tested_sha:
        raise VerificationError(
            f"CI plan tested_sha '{plan.candidate.tested_sha or '<missing>'}' does not match "
            f"current tested SHA '{expected_tested_sha}'"
        )
    if expected_head_sha and plan.candidate.head_sha != expected_head_sha:
        raise VerificationError(
            f"CI plan head_sha '{plan.candidate.head_sha or '<missing>'}' does not match "
            f"current head SHA '{expected_head_sha}'"
        )
    if current_attempt is not None and (plan.plan_attempt < 1 or plan.plan_attempt > current_attempt):
        raise VerificationError(
            f"CI plan plan_attempt {plan.plan_attempt} is invalid for current attempt {current_attempt}"
        )

    if verify_checkout:
        if not plan.candidate.tested_sha:
            raise VerificationError("checkout verification failed: CI plan has no tested_sha")
        checker = Path(__file__).resolve().parent / "verify-checkout.sh"
        check = subprocess.run(
            ["bash", str(checker), plan.candidate.tested_sha],
            check=False,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        if check.returncode != 0:
            detail = (check.stderr or check.stdout or "").strip()
            raise VerificationError(
                detail or f"checkout verification failed for {plan.candidate.tested_sha}"
            )

    planned_by_role: dict[str, list[PlannedJob]] = {role: [] for role in WORKFLOW_ROLES}
    for planned_job in plan.jobs:
        planned_by_role[planned_job.role].append(planned_job)

    for role in WORKFLOW_ROLES:
        actual = needs_results.get(role, "")
        required_jobs = planned_by_role[role]
        if required_jobs:
            if actual != "success":
                names = ", ".join(job.label for job in required_jobs)
                raise VerificationError(
                    f"required role '{role}' did not succeed (result: {actual or '<missing>'}; "
                    f"planned: {names})"
                )
        elif actual != "skipped":
            raise VerificationError(
                f"unselected role '{role}' must be skipped (got: {actual or '<missing>'})"
            )

    return plan


def _reconcile_actions(
    plan: CiPlan,
    *,
    plans_dir: Path,
    run_record: RunRecord,
    jobs: Sequence[JobRecord],
    expected_run_id: int | None,
    current_attempt: int | None,
) -> VerificationSummary:
    """Reconcile validated plan against Actions run, paginated jobs, and retained plans."""
    if expected_run_id is not None and run_record.id != expected_run_id:
        raise VerificationError(
            f"Actions run record id {run_record.id} does not match current run_id {expected_run_id}"
        )
    if run_record.run_attempt is None or run_record.run_attempt < 1:
        raise VerificationError(
            f"Actions run {run_record.id} has missing or invalid run_attempt {run_record.run_attempt!r}"
        )
    effective_attempt = current_attempt if current_attempt is not None else run_record.run_attempt
    if current_attempt is not None and run_record.run_attempt < current_attempt:
        raise VerificationError(
            f"Actions run {run_record.id} reports run_attempt {run_record.run_attempt}, "
            f"older than current attempt {current_attempt}"
        )
    if plan.plan_attempt > effective_attempt:
        raise VerificationError(
            f"CI plan plan_attempt {plan.plan_attempt} exceeds effective attempt {effective_attempt}"
        )
    if run_record.conclusion == "cancelled":
        raise VerificationError(
            f"workflow run {run_record.id} is cancelled and cannot supply CI proof"
        )
    if run_record.event != plan.event:
        raise VerificationError(
            f"Actions run event '{run_record.event}' does not match CI plan event '{plan.event}'"
        )
    if plan.candidate.head_sha and run_record.head_sha != plan.candidate.head_sha:
        raise VerificationError(
            f"Actions run head_sha '{run_record.head_sha}' does not match verified candidate "
            f"head_sha '{plan.candidate.head_sha}'"
        )

    for record in jobs:
        if record.run_id is not None and record.run_id != run_record.id:
            raise VerificationError(
                f"foreign job record '{record.name}' belongs to run {record.run_id}, expected {run_record.id}"
            )
        if expected_run_id is not None and record.run_id is not None and record.run_id != expected_run_id:
            raise VerificationError(
                f"foreign job record '{record.name}' belongs to run {record.run_id}, expected {expected_run_id}"
            )
        if record.run_attempt is None or record.run_attempt < 1 or record.run_attempt > effective_attempt:
            raise VerificationError(
                f"job '{record.name}' has missing or invalid run_attempt {record.run_attempt!r} "
                f"for current attempt {effective_attempt}"
            )
        if record.head_sha is not None and plan.candidate.head_sha and record.head_sha != plan.candidate.head_sha:
            raise VerificationError(
                f"job '{record.name}' (attempt {record.run_attempt}) tested head_sha "
                f"'{record.head_sha}', expected '{plan.candidate.head_sha}'"
            )

    retained_plans = load_retained_plans(
        plans_dir,
        expected_run_id=run_record.id,
        expected_event=plan.event,
        expected_candidate=plan.candidate,
    )
    current_retained = retained_plans.get(plan.plan_attempt)
    if current_retained is None:
        raise VerificationError(
            f"missing retained plan evidence for attempt {plan.plan_attempt} in '{plans_dir}'; "
            f"a complete rerun is required"
        )
    if current_retained.plan_digest != plan.plan_digest:
        raise VerificationError(
            f"retained plan evidence for attempt {plan.plan_attempt} does not match current CI plan "
            f"(digest {current_retained.plan_digest} != {plan.plan_digest}); a complete rerun is required"
        )

    resolved_entries = resolve_execution_origins(jobs)
    detect_exec_attempts = _detect_execution_attempts(
        resolved_entries, effective_attempt=effective_attempt
    )
    if not detect_exec_attempts or max(detect_exec_attempts) != plan.plan_attempt:
        raise VerificationError(
            f"current CI plan attempt {plan.plan_attempt} does not match latest '{DETECT_CHANGES_JOB_NAME}' "
            f"execution attempt {detect_exec_attempts}; missing attempt evidence; a complete rerun is required"
        )

    verified: list[VerifiedJobOutcome] = []
    for planned_job in plan.jobs:
        by_attempt = _group_resolved_attempts(resolved_entries, planned_job.name, planned_job.label)
        if not by_attempt:
            raise VerificationError(
                f"required job '{planned_job.label}' (role={planned_job.role}) is missing from "
                f"Actions run {run_record.id}"
            )
        if effective_attempt not in by_attempt:
            raise VerificationError(
                f"required job '{planned_job.label}' (role={planned_job.role}) is missing from "
                f"current attempt {effective_attempt}; older attempt records cannot satisfy "
                f"attempt {effective_attempt}"
            )

        current_entry = by_attempt[effective_attempt]
        origin = _verify_resolved_entry(
            current_entry,
            label=planned_job.label,
            effective_attempt=effective_attempt,
            by_attempt=by_attempt,
        )
        governing_attempt = max((a for a in detect_exec_attempts if a <= origin), default=None)
        if governing_attempt is None:
            raise VerificationError(
                f"cannot establish plan continuity for '{planned_job.label}' (origin attempt {origin}): "
                f"no '{DETECT_CHANGES_JOB_NAME}' execution precedes or matches attempt {origin}; "
                f"a complete rerun is required"
            )
        origin_plan = retained_plans.get(governing_attempt)
        if origin_plan is None:
            raise VerificationError(
                f"missing retained plan evidence for attempt {governing_attempt} required to verify "
                f"'{planned_job.label}' (origin attempt {origin}); a complete rerun is required"
            )
        origin_job = next((job for job in origin_plan.jobs if job.name == planned_job.name), None)
        if origin_job is None:
            raise VerificationError(
                f"retained plan for attempt {governing_attempt} does not include '{planned_job.label}'; "
                f"a complete rerun is required"
            )
        if origin_job.effective_spec() != planned_job.effective_spec():
            raise VerificationError(
                f"effective selection for '{planned_job.label}' changed between attempt "
                f"{governing_attempt} and current plan; a complete rerun is required"
            )

        verified.append(
            VerifiedJobOutcome(
                name=planned_job.name,
                role=planned_job.role,
                partition=planned_job.partition,
                newest_attempt=effective_attempt,
                origin_attempt=origin,
                carried=origin < effective_attempt,
            )
        )

    return VerificationSummary(plan=plan, run=run_record, verified_jobs=tuple(verified))


def verify_required_jobs(
    needs_results: Mapping[str, str],
    *,
    plan_raw: str,
    plans_dir: Path,
    run_record: RunRecord,
    jobs: Sequence[JobRecord],
    expected_run_id: int | None = None,
    current_attempt: int | None = None,
    expected_event: str = "",
    expected_tested_sha: str = "",
    expected_head_sha: str = "",
    verify_checkout: bool = False,
) -> VerificationSummary:
    """Verify every required job against the single effective plan and Actions records."""
    plan = _validate_pre_lookup(
        needs_results,
        plan_raw=plan_raw,
        expected_run_id=expected_run_id,
        current_attempt=current_attempt,
        expected_event=expected_event,
        expected_tested_sha=expected_tested_sha,
        expected_head_sha=expected_head_sha,
        verify_checkout=verify_checkout,
    )
    return _reconcile_actions(
        plan,
        plans_dir=plans_dir,
        run_record=run_record,
        jobs=jobs,
        expected_run_id=expected_run_id,
        current_attempt=current_attempt,
    )


def _load_actions_records(run_id: str) -> tuple[RunRecord, list[JobRecord]]:
    """Load run and paginated jobs from fixtures (if configured) or live Actions API."""
    run_file = os.environ.get("CI_ACTIONS_RUN_FILE")
    pages_file = os.environ.get("CI_ACTIONS_JOBS_PAGES_FILE")
    if run_file or pages_file:
        if not run_file or not pages_file:
            raise ActionsLookupError(
                "both CI_ACTIONS_RUN_FILE and CI_ACTIONS_JOBS_PAGES_FILE must be set together"
            )
        try:
            raw_run = json.loads(Path(run_file).read_text(encoding="utf-8"))
            if not isinstance(raw_run, Mapping):
                raise ActionsLookupError("Actions run fixture is not a JSON object")
            run_record = RunRecord.from_api(raw_run)
        except (OSError, json.JSONDecodeError, ValueError) as error:
            raise ActionsLookupError(f"malformed Actions run fixture: {error}") from error
        try:
            raw_pages = json.loads(Path(pages_file).read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as error:
            raise ActionsLookupError(f"malformed Actions jobs pages fixture: {error}") from error
        jobs, _ = parse_jobs_pages(raw_pages)
        return run_record, jobs
    return fetch_run_and_jobs(run_id)


def _parse_needs_args(args: Sequence[str]) -> dict[str, str]:
    if not args:
        raise VerificationError("usage: verify-required-jobs.sh role=result ...")
    needs: dict[str, str] = {}
    for token in args:
        if "=" not in token:
            raise VerificationError(f"malformed job result argument '{token}' (expected role=result)")
        role, value = token.split("=", 1)
        if not role:
            raise VerificationError(f"empty role in job result argument '{token}'")
        if role in needs:
            raise VerificationError(f"duplicate job result argument for role '{role}'")
        needs[role] = value
    return needs


def _parse_optional_int_env(name: str) -> int | None:
    raw = os.environ.get(name, "").strip()
    if not raw:
        return None
    try:
        value = int(raw)
    except ValueError as error:
        raise VerificationError(f"environment variable {name}={raw!r} is not an integer") from error
    if value < 1:
        raise VerificationError(f"environment variable {name}={raw!r} must be >= 1")
    return value


def main(argv: Sequence[str] | None = None) -> int:
    """CLI entry point invoked by .github/scripts/verify-required-jobs.sh."""
    args = list(sys.argv[1:] if argv is None else argv)
    try:
        needs = _parse_needs_args(args)
        plan_raw = os.environ.get("CI_PLAN", "")
        if not plan_raw and (plan_file := os.environ.get("CI_PLAN_FILE", "")):
            try:
                plan_raw = Path(plan_file).read_text(encoding="utf-8")
            except OSError as error:
                raise VerificationError(f"failed to read CI_PLAN_FILE '{plan_file}': {error}") from error

        expected_run_id = _parse_optional_int_env("GITHUB_RUN_ID")
        current_attempt = _parse_optional_int_env("GITHUB_RUN_ATTEMPT")
        expected_event = os.environ.get("WYRD_EVENT_NAME") or os.environ.get("GITHUB_EVENT_NAME") or ""
        expected_tested_sha = os.environ.get("GITHUB_SHA") or ""
        if expected_event == "pull_request":
            expected_head_sha = os.environ.get("CI_HEAD_SHA") or ""
        else:
            expected_head_sha = os.environ.get("CI_HEAD_SHA") or expected_tested_sha

        plan = _validate_pre_lookup(
            needs,
            plan_raw=plan_raw,
            expected_run_id=expected_run_id,
            current_attempt=current_attempt,
            expected_event=expected_event,
            expected_tested_sha=expected_tested_sha,
            expected_head_sha=expected_head_sha,
            verify_checkout=os.environ.get("WYRD_VERIFY_CHECKOUT") == "1",
        )

        plans_dir_raw = os.environ.get("CI_PLANS_DIR", "").strip()
        if not plans_dir_raw:
            raise VerificationError("CI_PLANS_DIR is required to verify retained plan continuity")
        plans_dir = Path(plans_dir_raw)

        run_id_str = os.environ.get("GITHUB_RUN_ID", "").strip() or (
            str(plan.run_id) if plan.run_id is not None else ""
        )
        try:
            run_record, jobs = _load_actions_records(run_id_str)
        except ActionsLookupError as error:
            raise VerificationError(f"Actions job lookup infrastructure failure: {error}") from error

        summary = _reconcile_actions(
            plan,
            plans_dir=plans_dir,
            run_record=run_record,
            jobs=jobs,
            expected_run_id=expected_run_id,
            current_attempt=current_attempt,
        )
    except VerificationError as error:
        print(f"required job verification failed: {error}", file=sys.stderr)
        return 1

    if summary.plan.accounted_empty:
        print(
            f"verified accounted empty CI plan (run {summary.run.id}, "
            f"digest {summary.plan.plan_digest[:12]})"
        )
    else:
        carried_count = sum(1 for item in summary.verified_jobs if item.carried)
        print(
            f"verified {len(summary.verified_jobs)} required job(s) in run {summary.run.id} "
            f"({carried_count} carried from earlier attempt(s), "
            f"digest {summary.plan.plan_digest[:12]})"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
