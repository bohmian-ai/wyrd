#!/usr/bin/env python3
"""Reconcile required CI workflow jobs against the single effective plan.

Usage: verify_required_jobs.py role=result ...

Reads the effective plan from CI_PLAN (or CI_PLAN_FILE), retained per-attempt
plans from CI_PLANS_DIR, and the workflow run's paginated job attempts from
GitHub Actions via ci_report.fetch_run_and_jobs (or fixture files via
CI_ACTIONS_RUN_FILE / CI_ACTIONS_JOBS_PAGES_FILE for self-tests).

Fails closed on failed detection, missing/malformed/tampered plans, unselected
or missing/skipped/failed/cancelled/unfinished required jobs, incomplete or
unavailable Actions listings, duplicate/ambiguous records in the same attempt,
or missing continuity evidence on partial reruns.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import subprocess
import sys
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path
from typing import Any

from ci_report import (
    ActionsLookupError,
    JobRecord,
    RunRecord,
    fetch_run_and_jobs,
    parse_jobs_pages,
)

PLAN_SCHEMA_VERSION = 1
DETECT_CHANGES_JOB_NAME = "detect changes"
WORKFLOW_ROLES: tuple[str, ...] = (
    "ci",
    "rust-client",
    "typescript",
    "python",
    "docs",
    "ui",
    "image",
    "build-rocky-bundle",
    "image-rocky",
)
CARRIED_CLOCK_SKEW_SECONDS = 5.0
PLAN_ARTIFACT_DIR_RE = re.compile(r"^ci-plan-attempt-(\d+)$")


class VerificationError(RuntimeError):
    """Raised when required CI job reconciliation fails."""


@dataclass(frozen=True)
class CandidateRef:
    """Verified Git candidate coordinates for a workflow run."""

    base_sha: str
    head_sha: str
    tested_sha: str

    def to_dict(self) -> dict[str, str]:
        return {
            "base_sha": self.base_sha,
            "head_sha": self.head_sha,
            "tested_sha": self.tested_sha,
        }


@dataclass(frozen=True)
class PlannedJob:
    """One required workflow job (or matrix child / partition) in the CI plan."""

    role: str
    name: str
    matrix: dict[str, Any]
    partition: str | None
    lanes: tuple[str, ...]
    packages: tuple[str, ...]
    targets: tuple[str, ...]
    features: tuple[str, ...]
    filters: tuple[str, ...]
    environment: str
    needs: tuple[str, ...]

    @property
    def label(self) -> str:
        """Human-readable identity including partition when present."""
        if self.partition is not None:
            return f"{self.name} (partition={self.partition})"
        return self.name

    def effective_spec(self) -> dict[str, Any]:
        """Canonical representation of everything that defines this job's work."""
        return {
            "role": self.role,
            "name": self.name,
            "matrix": self.matrix,
            "partition": self.partition,
            "lanes": list(self.lanes),
            "packages": list(self.packages),
            "targets": list(self.targets),
            "features": list(self.features),
            "filters": list(self.filters),
            "environment": self.environment,
            "needs": list(self.needs),
        }


@dataclass(frozen=True)
class CiPlan:
    """Validated effective CI plan produced by select-ci.py."""

    version: int
    event: str
    run_id: int | None
    plan_attempt: int
    candidate: CandidateRef
    full_gate: bool
    full_gate_reason: str
    bifrost_only: bool
    accounted_empty: bool
    selection: dict[str, tuple[str, ...]]
    jobs: tuple[PlannedJob, ...]
    plan_digest: str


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


def plan_digest(plan: Mapping[str, Any]) -> str:
    """Compute the canonical SHA-256 hex digest of a plan's effective content."""
    payload = {
        "version": plan["version"],
        "event": plan["event"],
        "candidate": plan["candidate"],
        "full_gate": plan["full_gate"],
        "bifrost_only": plan["bifrost_only"],
        "accounted_empty": plan["accounted_empty"],
        "selection": plan["selection"],
        "jobs": plan["jobs"],
    }
    encoded = json.dumps(payload, sort_keys=True, separators=(",", ":")).encode("utf-8")
    return hashlib.sha256(encoded).hexdigest()


def _require_str(raw: Mapping[str, Any], key: str, *, allow_empty: bool = False, context: str) -> str:
    value = raw.get(key)
    if not isinstance(value, str):
        raise VerificationError(f"{context}: field '{key}' must be a string")
    if not allow_empty and not value:
        raise VerificationError(f"{context}: field '{key}' must not be empty")
    return value


def _require_bool(raw: Mapping[str, Any], key: str, *, context: str) -> bool:
    value = raw.get(key)
    if not isinstance(value, bool):
        raise VerificationError(f"{context}: field '{key}' must be a boolean")
    return value


def _require_pos_int(
    raw: Mapping[str, Any], key: str, *, allow_none: bool = False, context: str
) -> int | None:
    value = raw.get(key)
    if value is None and allow_none:
        return None
    if isinstance(value, bool) or not isinstance(value, int) or value < 1:
        raise VerificationError(f"{context}: field '{key}' must be a positive integer")
    return value


def _require_str_list(raw: Mapping[str, Any], key: str, *, context: str) -> tuple[str, ...]:
    value = raw.get(key)
    if not isinstance(value, list) or not all(isinstance(item, str) for item in value):
        raise VerificationError(f"{context}: field '{key}' must be a list of strings")
    return tuple(value)


def parse_plan(raw: object, *, context: str = "CI plan") -> CiPlan:
    """Validate a decoded JSON plan object and verify its digest and invariants."""
    if not isinstance(raw, Mapping):
        raise VerificationError(f"{context} must be a JSON object")

    version = raw.get("version")
    if isinstance(version, bool) or version != PLAN_SCHEMA_VERSION:
        raise VerificationError(
            f"{context}: unsupported schema version {version!r} (expected {PLAN_SCHEMA_VERSION})"
        )

    event = _require_str(raw, "event", context=context)
    run_id = _require_pos_int(raw, "run_id", allow_none=True, context=context)
    plan_attempt = _require_pos_int(raw, "plan_attempt", context=context)
    assert plan_attempt is not None

    raw_candidate = raw.get("candidate")
    if not isinstance(raw_candidate, Mapping):
        raise VerificationError(f"{context}: field 'candidate' must be an object")
    candidate = CandidateRef(
        base_sha=_require_str(raw_candidate, "base_sha", allow_empty=True, context=f"{context}.candidate"),
        head_sha=_require_str(raw_candidate, "head_sha", allow_empty=True, context=f"{context}.candidate"),
        tested_sha=_require_str(raw_candidate, "tested_sha", allow_empty=True, context=f"{context}.candidate"),
    )

    full_gate = _require_bool(raw, "full_gate", context=context)
    full_gate_reason = _require_str(raw, "full_gate_reason", allow_empty=True, context=context)
    bifrost_only = _require_bool(raw, "bifrost_only", context=context)
    accounted_empty = _require_bool(raw, "accounted_empty", context=context)

    raw_selection = raw.get("selection")
    if not isinstance(raw_selection, Mapping):
        raise VerificationError(f"{context}: field 'selection' must be an object")
    selection_keys = ("changed_packages", "rust_packages", "lanes", "targets", "features", "filters")
    selection = {
        key: _require_str_list(raw_selection, key, context=f"{context}.selection")
        for key in selection_keys
    }

    raw_jobs = raw.get("jobs")
    if not isinstance(raw_jobs, list):
        raise VerificationError(f"{context}: field 'jobs' must be a list")

    jobs: list[PlannedJob] = []
    seen_names: set[str] = set()
    seen_identities: set[tuple[str, str, str | None]] = set()
    for index, item in enumerate(raw_jobs):
        job_ctx = f"{context}.jobs[{index}]"
        if not isinstance(item, Mapping):
            raise VerificationError(f"{job_ctx} must be an object")
        role = _require_str(item, "role", context=job_ctx)
        if role not in WORKFLOW_ROLES:
            raise VerificationError(f"{job_ctx}: unknown workflow role '{role}'")
        name = _require_str(item, "name", context=job_ctx)
        matrix = item.get("matrix")
        if not isinstance(matrix, Mapping):
            raise VerificationError(f"{job_ctx}: field 'matrix' must be an object")
        partition_val = item.get("partition")
        if partition_val is not None and (not isinstance(partition_val, str) or not partition_val):
            raise VerificationError(f"{job_ctx}: field 'partition' must be null or a non-empty string")
        environment = _require_str(item, "environment", context=job_ctx)

        planned = PlannedJob(
            role=role,
            name=name,
            matrix=dict(matrix),
            partition=partition_val,
            lanes=_require_str_list(item, "lanes", context=job_ctx),
            packages=_require_str_list(item, "packages", context=job_ctx),
            targets=_require_str_list(item, "targets", context=job_ctx),
            features=_require_str_list(item, "features", context=job_ctx),
            filters=_require_str_list(item, "filters", context=job_ctx),
            environment=environment,
            needs=_require_str_list(item, "needs", context=job_ctx),
        )
        if name in seen_names:
            raise VerificationError(f"{context}: duplicate planned job name '{name}'")
        seen_names.add(name)
        identity_key = (role, json.dumps(planned.matrix, sort_keys=True, separators=(",", ":")), planned.partition)
        if identity_key in seen_identities:
            raise VerificationError(f"{context}: duplicate planned job identity for '{planned.label}'")
        seen_identities.add(identity_key)
        jobs.append(planned)

    recorded_digest = _require_str(raw, "plan_digest", context=context)
    expected_digest = plan_digest(raw)
    if recorded_digest != expected_digest:
        raise VerificationError(
            f"{context}: plan_digest mismatch (recorded {recorded_digest}, expected {expected_digest})"
        )

    if not jobs:
        if full_gate:
            raise VerificationError(f"{context}: full_gate plan cannot contain zero jobs")
        if not accounted_empty:
            raise VerificationError(f"{context}: empty job list requires accounted_empty=true")
    elif accounted_empty:
        raise VerificationError(f"{context}: accounted_empty=true is invalid when jobs are planned")

    return CiPlan(
        version=version,
        event=event,
        run_id=run_id,
        plan_attempt=plan_attempt,
        candidate=candidate,
        full_gate=full_gate,
        full_gate_reason=full_gate_reason,
        bifrost_only=bifrost_only,
        accounted_empty=accounted_empty,
        selection=selection,
        jobs=tuple(jobs),
        plan_digest=recorded_digest,
    )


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


def _parse_iso(ts: str) -> datetime | None:
    try:
        return datetime.fromisoformat(ts)
    except ValueError:
        return None


def _group_attempts(jobs: Sequence[JobRecord], name: str, label: str) -> dict[int, JobRecord]:
    """Return {run_attempt: JobRecord} for `name`, failing on duplicates in an attempt."""
    by_attempt: dict[int, JobRecord] = {}
    for job in jobs:
        if job.name != name:
            continue
        if job.run_attempt in by_attempt:
            raise VerificationError(
                f"ambiguous/duplicate job records for '{label}' in attempt {job.run_attempt}"
            )
        by_attempt[job.run_attempt] = job
    return dict(sorted(by_attempt.items()))


def _origin_attempt(
    by_attempt: Mapping[int, JobRecord],
    newest: JobRecord,
    *,
    label: str,
    current_attempt: int | None,
) -> int:
    """Resolve the authoritative attempt where `newest` actually executed.

    GitHub lists untouched carried jobs again in later attempts with a new id
    and run_attempt but identical started_at and completed_at timestamps.
    """
    multi_attempt = (current_attempt is not None and current_attempt > 1) or newest.run_attempt > 1
    if multi_attempt and (not newest.started_at or not newest.completed_at):
        raise VerificationError(
            f"cannot establish execution continuity for '{label}' in attempt {newest.run_attempt}: "
            f"missing started_at/completed_at timestamps; a complete rerun is required"
        )
    if newest.started_at and newest.completed_at:
        matching = [
            attempt
            for attempt, record in by_attempt.items()
            if record.started_at == newest.started_at and record.completed_at == newest.completed_at
        ]
        origin = min(matching)
    else:
        origin = newest.run_attempt

    origin_record = by_attempt[origin]
    if origin_record.status != "completed" or origin_record.conclusion != "success":
        raise VerificationError(
            f"required job '{label}' origin attempt {origin} did not succeed "
            f"(status={origin_record.status or '<missing>'}, "
            f"conclusion={origin_record.conclusion or '<missing>'})"
        )

    # A carried copy whose original attempt record was omitted from the listing
    # retains its original started_at while receiving the rerun's later created_at.
    if origin == newest.run_attempt and newest.run_attempt > 1 and newest.started_at and newest.created_at:
        started_dt = _parse_iso(newest.started_at)
        created_dt = _parse_iso(newest.created_at)
        if started_dt is not None and created_dt is not None:
            if (created_dt - started_dt).total_seconds() > CARRIED_CLOCK_SKEW_SECONDS:
                raise VerificationError(
                    f"job '{label}' in attempt {newest.run_attempt} started at {newest.started_at} "
                    f"before its attempt created_at {newest.created_at}, indicating a carried copy "
                    f"whose original attempt evidence is missing; a complete rerun is required"
                )
    return origin


def _detect_execution_attempts(
    jobs: Sequence[JobRecord], *, current_attempt: int | None
) -> list[int]:
    """Return sorted unique origin attempts where `detect changes` actually ran."""
    by_attempt = _group_attempts(jobs, DETECT_CHANGES_JOB_NAME, DETECT_CHANGES_JOB_NAME)
    if not by_attempt:
        raise VerificationError(
            f"required job '{DETECT_CHANGES_JOB_NAME}' is missing from Actions job listing"
        )
    newest_attempt = max(by_attempt)
    newest = by_attempt[newest_attempt]
    if newest.status != "completed":
        raise VerificationError(
            f"required job '{DETECT_CHANGES_JOB_NAME}' is unfinished in attempt {newest_attempt} "
            f"(status={newest.status or '<missing>'})"
        )
    if newest.conclusion != "success":
        raise VerificationError(
            f"required job '{DETECT_CHANGES_JOB_NAME}' did not succeed in attempt {newest_attempt} "
            f"(conclusion={newest.conclusion or '<missing>'})"
        )

    origins: list[int] = []
    seen_spans: set[tuple[str, str]] = set()
    for attempt, record in by_attempt.items():
        if record.status != "completed" or record.conclusion != "success":
            continue
        multi_attempt = (current_attempt is not None and current_attempt > 1) or attempt > 1
        if multi_attempt and (not record.started_at or not record.completed_at):
            raise VerificationError(
                f"cannot establish continuity for '{DETECT_CHANGES_JOB_NAME}' in attempt {attempt}: "
                f"missing started_at/completed_at timestamps; a complete rerun is required"
            )
        if record.started_at and record.completed_at:
            span = (record.started_at, record.completed_at)
            if span in seen_spans:
                continue
            seen_spans.add(span)
            if attempt > 1 and record.created_at:
                started_dt = _parse_iso(record.started_at)
                created_dt = _parse_iso(record.created_at)
                if (
                    started_dt is not None
                    and created_dt is not None
                    and (created_dt - started_dt).total_seconds() > CARRIED_CLOCK_SKEW_SECONDS
                ):
                    raise VerificationError(
                        f"'{DETECT_CHANGES_JOB_NAME}' in attempt {attempt} appears to be a carried copy "
                        f"whose original attempt evidence is missing; a complete rerun is required"
                    )
        origins.append(attempt)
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
        head_proc = subprocess.run(
            ["git", "rev-parse", "--verify", "HEAD^{commit}"],
            check=False,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        actual_head = head_proc.stdout.strip()
        if head_proc.returncode != 0 or actual_head != plan.candidate.tested_sha:
            raise VerificationError(
                f"checkout verification failed: HEAD ({actual_head or 'unavailable'}) "
                f"does not match verified candidate SHA ({plan.candidate.tested_sha})"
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
        if record.head_sha is not None and plan.candidate.head_sha and record.head_sha != plan.candidate.head_sha:
            raise VerificationError(
                f"job '{record.name}' (attempt {record.run_attempt}) tested head_sha "
                f"'{record.head_sha}', expected '{plan.candidate.head_sha}'"
            )
        if record.run_attempt < 1 or (current_attempt is not None and record.run_attempt > current_attempt):
            raise VerificationError(
                f"job '{record.name}' has invalid run_attempt {record.run_attempt} "
                f"for current attempt {current_attempt}"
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

    detect_exec_attempts = _detect_execution_attempts(jobs, current_attempt=current_attempt)
    if not detect_exec_attempts or max(detect_exec_attempts) != plan.plan_attempt:
        raise VerificationError(
            f"current CI plan attempt {plan.plan_attempt} does not match latest '{DETECT_CHANGES_JOB_NAME}' "
            f"execution attempt {detect_exec_attempts}; missing attempt evidence; a complete rerun is required"
        )

    verified: list[VerifiedJobOutcome] = []
    for planned_job in plan.jobs:
        by_attempt = _group_attempts(jobs, planned_job.name, planned_job.label)
        if not by_attempt:
            raise VerificationError(
                f"required job '{planned_job.label}' (role={planned_job.role}) is missing from "
                f"Actions run {run_record.id}"
            )
        newest_attempt = max(by_attempt)
        newest = by_attempt[newest_attempt]
        if newest.status != "completed":
            raise VerificationError(
                f"required job '{planned_job.label}' is unfinished in attempt {newest_attempt} "
                f"(status={newest.status or '<missing>'})"
            )
        if newest.conclusion != "success":
            raise VerificationError(
                f"required job '{planned_job.label}' did not succeed in attempt {newest_attempt} "
                f"(conclusion={newest.conclusion or '<missing>'})"
            )

        origin = _origin_attempt(
            by_attempt,
            newest,
            label=planned_job.label,
            current_attempt=current_attempt,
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
                newest_attempt=newest_attempt,
                origin_attempt=origin,
                carried=origin < newest_attempt,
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
