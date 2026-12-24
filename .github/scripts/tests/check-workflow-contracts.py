#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.13"
# dependencies = ["pyyaml==6.0.3"]
# ///
"""Check workflow boundaries that no job result reveals when they break.

- The cloud workflows, which hold live credentials, run only on pushes to main.
- Every release publisher verifies the recorded digests and attests provenance.
- Every repository file a docs page embeds redeploys the docs when it changes.

The checks read parsed YAML, so commented-out configuration does not count.
Each run also breaks copies of the parsed workflows and requires every break to
be reported.
"""

from __future__ import annotations

import re
import sys
from collections.abc import Callable, Mapping, Sequence
from copy import deepcopy
from dataclasses import dataclass
from pathlib import Path, PurePosixPath
from typing import Any

import yaml

REPO = Path(__file__).resolve().parents[3]
WORKFLOWS = REPO / ".github" / "workflows"
DOCS_PAGES = REPO / "docs" / "src" / "content" / "docs"

CLOUD_WORKFLOWS = ("storage-integration-cloud.yml", "kms-integration-cloud.yml")
MAIN_PUSH = {"push": {"branches": ["main"]}}

# Jobs that publish bytes an earlier job built and tested.
PUBLISHERS = frozenset(
    {"publish-pypi", "publish-npm", "publish-docker", "publish-binaries", "publish-crates"}
)
# Only tags images that publish-docker already verified, pushed, and attested.
MANIFEST_JOB = "publish-docker-manifests"

VERIFY_SCRIPT = ".github/scripts/verify-release-artifacts.sh"
ATTEST_ACTION = "actions/attest-build-provenance@"
UNVERIFIED = "does not verify recorded digests"
UNATTESTED = "does not attest provenance"
# The whole command, alone or looped over directories. Nothing may follow it, so
# `|| true`, a pipe, or `&` cannot hide its failure.
VERIFY_COMMAND = re.compile(
    rf"""bash {re.escape(VERIFY_SCRIPT)} [\w./-]+"""
    rf"""|for (\w+) in [\w./*-]+; do bash {re.escape(VERIFY_SCRIPT)} "\$\1"; done"""
)

# Shells GitHub runs with `-e`: its Linux default when none is set, and `bash`.
# Any other value, such as `bash {0}`, may run on past a failed command.
FAIL_FAST_SHELLS = (None, "bash")
MALFORMED_DEFAULTS = "malformed defaults"

# The tag and path forms docs/src/lib/mdx/code-from-file.js resolves.
EMBED = re.compile(r"<CodeFromFile\b([^>]*?)/>")
EMBED_FILE = re.compile(r'\bfile="[^"]*?((?:crates|examples|fixtures|python|sdks)/[^"]*)"')


# A parsed workflow, whose trigger mapping is always under "on".
Workflow = dict[str, Any]


# Edits a parsed workflow through it, one of its jobs, and one of that job's steps.
Break = Callable[[Workflow, dict[str, Any], dict[str, Any]], None]


def shell_code(line: str) -> str:
    """Return a shell line without its comment or surrounding space."""
    return re.sub(r"(^|\s)#.*", "", line).strip()


def default_shell(owner: Mapping[str, Any], inherited: object) -> object:
    """Return the shell a workflow or job gives steps that set none.

    Malformed defaults anywhere yield MALFORMED_DEFAULTS, never a usable shell.
    """
    defaults = owner.get("defaults", {})
    run = defaults.get("run", {}) if isinstance(defaults, Mapping) else None
    if inherited == MALFORMED_DEFAULTS or not isinstance(run, Mapping):
        return MALFORMED_DEFAULTS
    shell = run.get("shell")
    return inherited if shell is None else shell


@dataclass(frozen=True)
class Embed:
    """One repository file embedded in a docs page."""

    page: str
    file: str


@dataclass(frozen=True)
class Step:
    """What a workflow step executes, and whether its failure stops the job."""

    run: str
    uses: str
    shell: object
    required: bool

    @classmethod
    def parse(cls, raw: Mapping[str, Any], inherited_shell: object) -> Step:
        """Read one step; a condition or a tolerated failure makes it optional."""
        shell = raw.get("shell")
        if shell is None or inherited_shell == MALFORMED_DEFAULTS:
            shell = inherited_shell
        return cls(
            run=raw.get("run", ""),
            uses=raw.get("uses", ""),
            shell=shell,
            required=not {"if", "continue-on-error"} & raw.keys(),
        )

    def verifies_digests(self) -> bool:
        """Whether the step always runs the recorded-digest check and fails with it.

        The check must be the script's first command, so no earlier `set +e`,
        `exit`, or enclosing block can disable it. The shell must stop at the
        first error, so a loop cannot run on past a failed directory.
        """
        first = next(filter(None, map(shell_code, self.run.splitlines())), "")
        return (
            self.required
            and self.shell in FAIL_FAST_SHELLS
            and VERIFY_COMMAND.fullmatch(first) is not None
        )

    def attests_provenance(self) -> bool:
        """Whether the step always attests build provenance."""
        return self.required and self.uses.startswith(ATTEST_ACTION)


def load_workflow(name: str) -> Workflow:
    """Parse a workflow; YAML 1.1 reads its bare `on` key as true."""
    document = yaml.safe_load((WORKFLOWS / name).read_text())
    if True in document:
        document["on"] = document.pop(True)
    return document


def cloud_trigger_errors(name: str, trigger: object) -> list[str]:
    """Report a cloud workflow that anything but a push to main can start."""
    if trigger == MAIN_PUSH:
        return []
    return [f"{name}: must run only on push to branches [main], found {trigger}"]


def publisher_errors(release: Workflow) -> list[str]:
    """Report publishers that skip digest verification or attestation."""
    jobs = release["jobs"]
    found = {name for name in jobs if name.startswith("publish-")}
    errors = [
        f"release.yml: {name} was added or removed; update PUBLISHERS"
        for name in sorted(found ^ (PUBLISHERS | {MANIFEST_JOB}))
    ]
    for name in sorted(PUBLISHERS & found):
        shell = default_shell(jobs[name], default_shell(release, None))
        steps = [Step.parse(raw, shell) for raw in jobs[name]["steps"]]
        if not any(step.verifies_digests() for step in steps):
            errors.append(f"release.yml: {name} {UNVERIFIED}")
        if not any(step.attests_provenance() for step in steps):
            errors.append(f"release.yml: {name} {UNATTESTED}")
    return errors


def page_embeds(page: Path) -> list[Embed]:
    """Return every file a page embeds, including from tags split across lines."""
    name = str(page.relative_to(REPO))
    embeds = []
    for tag in EMBED.finditer(page.read_text()):
        file = EMBED_FILE.search(tag[1])
        if file is None:
            raise ValueError(f"{name}: embed names no repository file: {tag[0]}")
        embeds.append(Embed(name, file[1]))
    return embeds


def docs_filter_errors(paths: Sequence[str], embeds: Sequence[Embed]) -> list[str]:
    """Report embedded files whose change would not redeploy the docs."""
    # full_match agrees with GitHub's filters only on `*` and `**`.
    unsupported = [path for path in paths if re.search(r"[!?+\[\]]", path)]
    if unsupported:
        return [f"publish-docs.yml: path filters this check cannot read: {unsupported}"]
    return [
        f"publish-docs.yml: no push path covers {embed.file}, embedded by {embed.page}"
        for embed in embeds
        if not any(PurePosixPath(embed.file).full_match(path) for path in paths)
    ]


def edit_command(edit: Callable[[str], str]) -> Break:
    """Return a break that rewrites the line running the digest check."""

    def apply(_release: Workflow, _job: dict[str, Any], step: dict[str, Any]) -> None:
        lines = [shell_code(line) for line in step["run"].splitlines()]
        step["run"] = "\n".join(edit(line) if VERIFY_SCRIPT in line else line for line in lines)

    return apply


def set_step(key: str, value: object) -> Break:
    """Return a break that sets one key of the step running the digest check."""
    return lambda _release, _job, step: step.update({key: value})


def set_defaults(*, workflow: object = None, job: object = None) -> Break:
    """Return a break that leaves exactly these `defaults` to choose the shell."""

    def apply(release: Workflow, publisher: dict[str, Any], step: dict[str, Any]) -> None:
        step.pop("shell", None)
        for owner, defaults in ((release, workflow), (publisher, job)):
            owner.pop("defaults", None)
            if defaults is not None:
                owner["defaults"] = defaults

    return apply


SAFE_DEFAULTS = {"run": {"shell": "bash"}}
UNSAFE_DEFAULTS = {"run": {"shell": "bash {0}"}}

# Each edit leaves a step that names the digest check but may not fail with it.
VERIFY_BREAKS: Mapping[str, Break] = {
    "commented out": edit_command(lambda line: line.replace("bash ", "# bash ")),
    "ending in || true": edit_command(lambda line: f"{line} || true"),
    "ending in || :": edit_command(lambda line: f"{line} || :"),
    "tolerated inside its loop": edit_command(
        lambda line: re.sub(r"( \S+?)(; done)?$", r"\1 || true\2", line)
    ),
    "after set +e": edit_command(lambda line: f"set +e\n{line}"),
    "with continue-on-error": set_step("continue-on-error", True),
    "with an if": set_step("if", "github.event_name == 'push'"),
    "with shell bash {0}": set_step("shell", "bash {0}"),
    "under workflow shell bash {0}": set_defaults(workflow=UNSAFE_DEFAULTS),
    "under job shell bash {0}": set_defaults(job=UNSAFE_DEFAULTS),
    "under job shell bash {0} over a safe workflow shell": set_defaults(
        workflow=SAFE_DEFAULTS, job=UNSAFE_DEFAULTS
    ),
    "under malformed workflow defaults": set_defaults(workflow="bash", job=SAFE_DEFAULTS),
    "under malformed job defaults": set_defaults(job="bash"),
    "under malformed workflow defaults.run": set_defaults(workflow={"run": None}),
    "under malformed job defaults.run": set_defaults(job={"run": ["bash"]}),
}


def undetected_publisher_breaks(release: Workflow) -> list[str]:
    """Break every publisher's evidence steps and return each break not reported."""
    missed = []
    for name in sorted(PUBLISHERS):
        for change, apply in VERIFY_BREAKS.items():
            broken = deepcopy(release)
            job = broken["jobs"][name]
            for step in job["steps"]:
                if VERIFY_SCRIPT in step.get("run", ""):
                    apply(broken, job, step)
            if f"release.yml: {name} {UNVERIFIED}" not in publisher_errors(broken):
                missed.append(f"release.yml: {name} digest check {change}")

        broken = deepcopy(release)
        steps = broken["jobs"][name]["steps"]
        steps[:] = [step for step in steps if not step.get("uses", "").startswith(ATTEST_ACTION)]
        if f"release.yml: {name} {UNATTESTED}" not in publisher_errors(broken):
            missed.append(f"release.yml: {name} attestation removed")
    return missed


def undetected_breaks(
    release: Workflow, docs_paths: Sequence[str], embeds: Sequence[Embed]
) -> list[str]:
    """Break each contract and return each break not reported."""
    triggers: dict[str, object] = {
        "any branch": {"push": None},
        "an extra branch": {"push": {"branches": ["main", "dev"]}},
        "manual dispatch": MAIN_PUSH | {"workflow_dispatch": None},
        "pull requests": MAIN_PUSH | {"pull_request": None},
    }
    missed = [
        f"cloud workflow allowing {change}"
        for change, trigger in triggers.items()
        if not cloud_trigger_errors("self-test", trigger)
    ]
    missed += undetected_publisher_breaks(release)
    missed += [
        f"publish-docs.yml: '{removed}' removed"
        for removed in ("examples/**", "fixtures/cards/**")
        if not docs_filter_errors([path for path in docs_paths if path != removed], embeds)
    ]
    return missed


def main() -> int:
    """Check the repository's workflows, then that the checks catch breaks."""
    release = load_workflow("release.yml")
    docs_paths = load_workflow("publish-docs.yml")["on"]["push"]["paths"]
    embeds = [embed for page in sorted(DOCS_PAGES.rglob("*.md*")) for embed in page_embeds(page)]

    errors = [
        error
        for name in CLOUD_WORKFLOWS
        for error in cloud_trigger_errors(name, load_workflow(name)["on"])
    ]
    errors += publisher_errors(release)
    errors += docs_filter_errors(docs_paths, embeds)
    # A break of an already broken workflow proves nothing.
    if not errors:
        errors = [
            f"undetected break: {gap}" for gap in undetected_breaks(release, docs_paths, embeds)
        ]
    for error in errors:
        print(error, file=sys.stderr)
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
