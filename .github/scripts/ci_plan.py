#!/usr/bin/env python3
"""Canonical CI plan schema, serialization, digest, and structural validation.

Shared by select-ci.py (producer), verify_required_jobs.py (consumer), and
their self-tests so there is a single authoritative definition of the plan
contract.
"""

from __future__ import annotations

import hashlib
import json
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from types import MappingProxyType
from typing import Any

PLAN_SCHEMA_VERSION = 1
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


class PlanValidationError(ValueError):
    """Raised when a serialized CI plan is malformed, tampered, or contradictory."""


def compute_plan_digest(plan: Mapping[str, Any]) -> str:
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


def _require_str(
    raw: Mapping[str, Any], key: str, *, allow_empty: bool = False, context: str
) -> str:
    value = raw.get(key)
    if not isinstance(value, str):
        raise PlanValidationError(f"{context}: field '{key}' must be a string")
    if not allow_empty and not value:
        raise PlanValidationError(f"{context}: field '{key}' must not be empty")
    return value


def _require_bool(raw: Mapping[str, Any], key: str, *, context: str) -> bool:
    value = raw.get(key)
    if not isinstance(value, bool):
        raise PlanValidationError(f"{context}: field '{key}' must be a boolean")
    return value


def _require_pos_int(
    raw: Mapping[str, Any], key: str, *, allow_none: bool = False, context: str
) -> int | None:
    value = raw.get(key)
    if value is None and allow_none:
        return None
    if isinstance(value, bool) or not isinstance(value, int) or value < 1:
        raise PlanValidationError(f"{context}: field '{key}' must be a positive integer")
    return value


def _require_str_list(raw: Mapping[str, Any], key: str, *, context: str) -> tuple[str, ...]:
    value = raw.get(key)
    if not isinstance(value, list) or not all(isinstance(item, str) for item in value):
        raise PlanValidationError(f"{context}: field '{key}' must be a list of strings")
    return tuple(value)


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

    @classmethod
    def from_dict(cls, raw: object, *, context: str) -> CandidateRef:
        if not isinstance(raw, Mapping):
            raise PlanValidationError(f"{context}: field 'candidate' must be an object")
        sub = f"{context}.candidate"
        return cls(
            base_sha=_require_str(raw, "base_sha", allow_empty=True, context=sub),
            head_sha=_require_str(raw, "head_sha", allow_empty=True, context=sub),
            tested_sha=_require_str(raw, "tested_sha", allow_empty=True, context=sub),
        )


@dataclass(frozen=True)
class SelectionSummary:
    """Aggregated effective selection retained alongside planned jobs."""

    changed_packages: tuple[str, ...] = ()
    rust_packages: tuple[str, ...] = ()
    lanes: tuple[str, ...] = ()
    targets: tuple[str, ...] = ()
    features: tuple[str, ...] = ()
    filters: tuple[str, ...] = ()

    def non_empty_fields(self) -> tuple[str, ...]:
        """Return the names of all selection fields that contain at least one entry."""
        fields = (
            ("changed_packages", self.changed_packages),
            ("rust_packages", self.rust_packages),
            ("lanes", self.lanes),
            ("targets", self.targets),
            ("features", self.features),
            ("filters", self.filters),
        )
        return tuple(name for name, values in fields if values)

    def is_empty(self) -> bool:
        """Whether every selection field is empty."""
        return not self.non_empty_fields()

    def to_dict(self) -> dict[str, list[str]]:
        return {
            "changed_packages": list(self.changed_packages),
            "rust_packages": list(self.rust_packages),
            "lanes": list(self.lanes),
            "targets": list(self.targets),
            "features": list(self.features),
            "filters": list(self.filters),
        }

    @classmethod
    def from_dict(cls, raw: object, *, context: str) -> SelectionSummary:
        if not isinstance(raw, Mapping):
            raise PlanValidationError(f"{context}: field 'selection' must be an object")
        sub = f"{context}.selection"
        return cls(
            changed_packages=_require_str_list(raw, "changed_packages", context=sub),
            rust_packages=_require_str_list(raw, "rust_packages", context=sub),
            lanes=_require_str_list(raw, "lanes", context=sub),
            targets=_require_str_list(raw, "targets", context=sub),
            features=_require_str_list(raw, "features", context=sub),
            filters=_require_str_list(raw, "filters", context=sub),
        )


@dataclass(frozen=True)
class PlannedJob:
    """One required workflow job (or matrix child / partition) in the CI plan."""

    role: str
    name: str
    matrix: Mapping[str, Any] = field(default_factory=dict)
    partition: str | None = None
    lanes: tuple[str, ...] = ()
    packages: tuple[str, ...] = ()
    targets: tuple[str, ...] = ()
    features: tuple[str, ...] = ()
    filters: tuple[str, ...] = ()
    environment: str = "ubuntu-24.04"
    needs: tuple[str, ...] = ()

    def __post_init__(self) -> None:
        if self.role not in WORKFLOW_ROLES:
            raise PlanValidationError(f"planned job '{self.name}': unknown workflow role '{self.role}'")
        if not isinstance(self.name, str) or not self.name:
            raise PlanValidationError("planned job: field 'name' must not be empty")
        if not isinstance(self.matrix, Mapping):
            raise PlanValidationError(f"planned job '{self.name}': field 'matrix' must be an object")
        if self.partition is not None and (not isinstance(self.partition, str) or not self.partition):
            raise PlanValidationError(
                f"planned job '{self.name}': field 'partition' must be null or a non-empty string"
            )
        if not isinstance(self.environment, str) or not self.environment:
            raise PlanValidationError(f"planned job '{self.name}': field 'environment' must not be empty")
        # Freeze a defensive copy so external mutations cannot invalidate plan_digest.
        object.__setattr__(self, "matrix", MappingProxyType(dict(self.matrix)))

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
            "matrix": dict(self.matrix),
            "partition": self.partition,
            "lanes": list(self.lanes),
            "packages": list(self.packages),
            "targets": list(self.targets),
            "features": list(self.features),
            "filters": list(self.filters),
            "environment": self.environment,
            "needs": list(self.needs),
        }

    def to_dict(self) -> dict[str, Any]:
        """Serialize this job using its canonical effective schema."""
        return self.effective_spec()

    @classmethod
    def from_dict(cls, raw: object, *, context: str) -> PlannedJob:
        if not isinstance(raw, Mapping):
            raise PlanValidationError(f"{context} must be an object")
        role = _require_str(raw, "role", context=context)
        if role not in WORKFLOW_ROLES:
            raise PlanValidationError(f"{context}: unknown workflow role '{role}'")
        name = _require_str(raw, "name", context=context)
        matrix = raw.get("matrix")
        if not isinstance(matrix, Mapping):
            raise PlanValidationError(f"{context}: field 'matrix' must be an object")
        partition_val = raw.get("partition")
        if partition_val is not None and (not isinstance(partition_val, str) or not partition_val):
            raise PlanValidationError(
                f"{context}: field 'partition' must be null or a non-empty string"
            )
        environment = _require_str(raw, "environment", context=context)
        return cls(
            role=role,
            name=name,
            matrix=dict(matrix),
            partition=partition_val,
            lanes=_require_str_list(raw, "lanes", context=context),
            packages=_require_str_list(raw, "packages", context=context),
            targets=_require_str_list(raw, "targets", context=context),
            features=_require_str_list(raw, "features", context=context),
            filters=_require_str_list(raw, "filters", context=context),
            environment=environment,
            needs=_require_str_list(raw, "needs", context=context),
        )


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
    selection: SelectionSummary
    jobs: tuple[PlannedJob, ...]
    plan_digest: str

    def __post_init__(self) -> None:
        self._validate_invariants(context="CI plan")

    def _validate_invariants(self, *, context: str) -> None:
        """Enforce structural, identity, digest, and empty-plan invariants."""
        if isinstance(self.version, bool) or self.version != PLAN_SCHEMA_VERSION:
            raise PlanValidationError(
                f"{context}: unsupported schema version {self.version!r} (expected {PLAN_SCHEMA_VERSION})"
            )
        if not isinstance(self.event, str) or not self.event:
            raise PlanValidationError(f"{context}: field 'event' must not be empty")
        if self.run_id is not None and (
            isinstance(self.run_id, bool) or not isinstance(self.run_id, int) or self.run_id < 1
        ):
            raise PlanValidationError(f"{context}: field 'run_id' must be a positive integer")
        if (
            isinstance(self.plan_attempt, bool)
            or not isinstance(self.plan_attempt, int)
            or self.plan_attempt < 1
        ):
            raise PlanValidationError(f"{context}: field 'plan_attempt' must be a positive integer")

        seen_names: set[str] = set()
        seen_identities: set[tuple[str, str, str | None]] = set()
        for planned in self.jobs:
            if planned.name in seen_names:
                raise PlanValidationError(f"{context}: duplicate planned job name '{planned.name}'")
            seen_names.add(planned.name)
            identity_key = (
                planned.role,
                json.dumps(dict(planned.matrix), sort_keys=True, separators=(",", ":")),
                planned.partition,
            )
            if identity_key in seen_identities:
                raise PlanValidationError(
                    f"{context}: duplicate planned job identity for '{planned.label}'"
                )
            seen_identities.add(identity_key)

        expected_digest = compute_plan_digest(self.to_dict())
        if self.plan_digest != expected_digest:
            raise PlanValidationError(
                f"{context}: plan_digest mismatch (recorded {self.plan_digest}, expected {expected_digest})"
            )

        if self.accounted_empty:
            if self.jobs:
                raise PlanValidationError(
                    f"{context}: accounted_empty=true is invalid when jobs are planned"
                )
            if self.full_gate:
                raise PlanValidationError(
                    f"{context}: accounted_empty=true is invalid when full_gate=true"
                )
            if self.bifrost_only:
                raise PlanValidationError(
                    f"{context}: accounted_empty=true is invalid when bifrost_only=true"
                )
            non_empty = self.selection.non_empty_fields()
            if non_empty:
                raise PlanValidationError(
                    f"{context}: contradictory empty plan has accounted_empty=true with non-empty "
                    f"selection field(s): {', '.join(non_empty)}"
                )
        elif not self.jobs:
            if self.full_gate:
                raise PlanValidationError(f"{context}: full_gate plan cannot contain zero jobs")
            if self.bifrost_only:
                raise PlanValidationError(f"{context}: bifrost_only plan cannot contain zero jobs")
            raise PlanValidationError(f"{context}: empty job list requires accounted_empty=true")

    @classmethod
    def create(
        cls,
        *,
        event: str,
        run_id: int | None,
        plan_attempt: int,
        candidate: CandidateRef,
        full_gate: bool,
        full_gate_reason: str = "",
        bifrost_only: bool = False,
        selection: SelectionSummary = SelectionSummary(),
        jobs: Sequence[PlannedJob] = (),
        accounted_empty: bool | None = None,
    ) -> CiPlan:
        """Construct a canonical plan and compute its content digest."""
        plan_jobs = tuple(jobs)
        is_empty = (not full_gate) and (not plan_jobs) if accounted_empty is None else accounted_empty
        unsigned = {
            "version": PLAN_SCHEMA_VERSION,
            "event": event,
            "candidate": candidate.to_dict(),
            "full_gate": full_gate,
            "bifrost_only": bifrost_only,
            "accounted_empty": is_empty,
            "selection": selection.to_dict(),
            "jobs": [job.to_dict() for job in plan_jobs],
        }
        return cls(
            version=PLAN_SCHEMA_VERSION,
            event=event,
            run_id=run_id,
            plan_attempt=plan_attempt,
            candidate=candidate,
            full_gate=full_gate,
            full_gate_reason=full_gate_reason,
            bifrost_only=bifrost_only,
            accounted_empty=is_empty,
            selection=selection,
            jobs=plan_jobs,
            plan_digest=compute_plan_digest(unsigned),
        )

    def to_dict(self) -> dict[str, Any]:
        """Serialize the full plan including its digest."""
        return {
            "version": self.version,
            "event": self.event,
            "run_id": self.run_id,
            "plan_attempt": self.plan_attempt,
            "candidate": self.candidate.to_dict(),
            "full_gate": self.full_gate,
            "full_gate_reason": self.full_gate_reason,
            "bifrost_only": self.bifrost_only,
            "accounted_empty": self.accounted_empty,
            "selection": self.selection.to_dict(),
            "jobs": [job.to_dict() for job in self.jobs],
            "plan_digest": self.plan_digest,
        }

    def to_json(self) -> str:
        """Serialize the plan to compact canonical JSON."""
        return json.dumps(self.to_dict(), separators=(",", ":"))

    @classmethod
    def from_dict(cls, raw: object, *, context: str = "CI plan") -> CiPlan:
        """Validate a decoded JSON plan object, its digest, and its invariants."""
        if not isinstance(raw, Mapping):
            raise PlanValidationError(f"{context} must be a JSON object")

        version = raw.get("version")
        if isinstance(version, bool) or version != PLAN_SCHEMA_VERSION:
            raise PlanValidationError(
                f"{context}: unsupported schema version {version!r} (expected {PLAN_SCHEMA_VERSION})"
            )

        event = _require_str(raw, "event", context=context)
        run_id = _require_pos_int(raw, "run_id", allow_none=True, context=context)
        plan_attempt = _require_pos_int(raw, "plan_attempt", context=context)
        assert plan_attempt is not None

        candidate = CandidateRef.from_dict(raw.get("candidate"), context=context)
        full_gate = _require_bool(raw, "full_gate", context=context)
        full_gate_reason = _require_str(raw, "full_gate_reason", allow_empty=True, context=context)
        bifrost_only = _require_bool(raw, "bifrost_only", context=context)
        accounted_empty = _require_bool(raw, "accounted_empty", context=context)
        selection = SelectionSummary.from_dict(raw.get("selection"), context=context)

        raw_jobs = raw.get("jobs")
        if not isinstance(raw_jobs, list):
            raise PlanValidationError(f"{context}: field 'jobs' must be a list")

        jobs = tuple(
            PlannedJob.from_dict(item, context=f"{context}.jobs[{index}]")
            for index, item in enumerate(raw_jobs)
        )
        recorded_digest = _require_str(raw, "plan_digest", context=context)
        try:
            return cls(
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
                jobs=jobs,
                plan_digest=recorded_digest,
            )
        except PlanValidationError as error:
            message = str(error)
            if context != "CI plan" and message.startswith("CI plan: "):
                raise PlanValidationError(f"{context}: {message.removeprefix('CI plan: ')}") from error
            raise
