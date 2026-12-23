"""Register wyrd-example-py for pull request review once GitHub covers it.

`example-app.sh register` runs this in the app's environment, with the
production SDK and the ambient development credential. It waits for the
tenant's GitHub connection to cover the demo repository, then declares a
Repository Card through the ordinary Cards API: the provider host and
repository id come from that connection entry, and the one binding runs the
Verifier `example-app.sh setup` declared on every pull request. It exits 0
once the declared version is selected with exactly that binding, and 1 on any
refusal. A server without a GitHub App leaves review off and exits 0.

With `--review N` (`dev:full` passes it against its local GitHub App), it
then requests a review of pull request N through the same connection, waits
for every member's verdict and prints the UI links that inspect it.
"""

from __future__ import annotations

import json
import os
import sys
import tempfile
import time
from pathlib import Path
from typing import TYPE_CHECKING

from wyrd import WyrdError
from wyrd.cards import CardKind, CardRef, Cards
from wyrd.github import GithubConnection
from wyrd.verify import Execution

if TYPE_CHECKING:
    from wyrd.github import GithubConnectionView

REPOSITORY = "bohmian-ai/wyrd-example-py"


def ui_origin() -> str:
    """Resolve the single public console origin from WYRD_PUBLIC_URL or the server default."""
    base = os.environ.get("WYRD_PUBLIC_URL") or "http://localhost:8080"
    return f"{base.rstrip('/')}/t/dev"


def waiting_for(view: GithubConnectionView) -> str | None:
    """Why `view` cannot register the demo yet, or `None` once it can."""
    if view["state"] != "active":
        return f"GitHub connection is {view['state']}"
    if not any(entry["full_name"].lower() == REPOSITORY for entry in view["repositories"]):
        return f"GitHub connection does not cover {REPOSITORY}"
    return None


def wait(github: GithubConnection, poll_seconds: float) -> GithubConnectionView | None:
    """The first connection view covering the demo; `None` without a GitHub App."""
    reported = None
    while True:
        try:
            view = github.get()
        except WyrdError as error:
            if error.code == "WYRD_GITHUB_503_NOT_CONFIGURED":
                return None
            raise
        reason = waiting_for(view)
        if reason is None:
            return view
        if reason != reported:
            print(f"review       waiting: {reason}; connect it in Settings", flush=True)
            reported = reason
        time.sleep(poll_seconds)


def declare(cards: Cards, view: GithubConnectionView) -> tuple[CardRef, CardRef]:
    """Declare the demo's Repository and return it with its exact Verifier.

    Raises:
        WyrdError: the server's refusal of the declaration.
        RuntimeError: when the declared version is not selected with exactly
            the seeded Verifier's pull request binding.
    """
    verifier = cards.get(cards.declare_from_path(Path("review/code-review.yaml")).root).card_ref
    entry = next(e for e in view["repositories"] if e["full_name"].lower() == REPOSITORY)
    card = {
        "apiVersion": "wyrd/v1",
        "kind": "Repository",
        "metadata": {"name": "wyrd-example-py"},
        "spec": {
            "host": view["host"],
            "repository_id": entry["repository_id"],
            "verified_by": [
                {
                    "verifier": {
                        "kind": "Verifier",
                        "name": verifier.name,
                        "version": verifier.version,
                    },
                    "runs_on": {"kind": "pull_request"},
                }
            ],
        },
    }
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / "repository.yaml"
        path.write_text(json.dumps(card))
        root = cards.declare_from_path(path).root
    declared = cards.get(root)
    selection = (declared.status or {}).get("repository") or {}
    bindings = declared.spec.get("verified_by", [])
    bound = [binding["verifier"] for binding in bindings]
    if (
        root.kind != CardKind.Repository
        or selection.get("selected") is not True
        or selection.get("selected_version") != root.version
        or selection.get("full_name", "").lower() != REPOSITORY
        or len(bound) != 1
        or bound[0].get("uid", verifier.uid) != verifier.uid
        or (bound[0].get("name"), bound[0].get("version")) != (verifier.name, verifier.version)
        or bindings[0].get("runs_on") != {"kind": "pull_request"}
    ):
        raise RuntimeError(
            f"{root} is not selected with exactly {verifier} on pull requests: {selection} {bindings}"
        )
    return root, verifier


def review(
    github: GithubConnection, view: GithubConnectionView, root: CardRef, number: int
) -> None:
    """Review pull request `number`, wait for each member and print its links.

    Raises:
        WyrdError: the server's refusal, or a member that errors or times out.
    """
    entry = next(e for e in view["repositories"] if e["full_name"].lower() == REPOSITORY)
    answer = github.review_pull_request(
        host=view["host"],
        repository_id=str(entry["repository_id"]),
        number=number,
        idempotency_key=f"dev-full-review-{number}",
    )
    origin = ui_origin()
    pull = f"{origin}/repositories/{root.name}/pulls/{number}?set={answer['generation']}"
    print(f"review       pull request #{number} admitted: {pull}", flush=True)
    for execution in answer["executions"]:
        verdict = Execution.connect(execution).wait(300).verdict
        print(
            f"review       #{number} {verdict}; report {origin}/verify/executions/{execution}?node=report",
            flush=True,
        )


def main() -> int:
    arguments = sys.argv[1:]
    number = None
    if arguments[:1] == ["--review"]:
        number, arguments = int(arguments[1]), arguments[2:]
    poll_seconds = float(arguments[0]) if arguments else 2.0
    try:
        view = wait(GithubConnection(), poll_seconds)
        if view is None:
            print(
                "review       off: this server has no GitHub App (see CONTRIBUTING.md)", flush=True
            )
            return 0
        root, verifier = declare(Cards(), view)
        print(
            f"review       registered {REPOSITORY} as {root.kind.name}/{root.name}@{root.version}, "
            f"reviewing pull requests with {verifier.kind.name}/{verifier.name}@{verifier.version}",
            flush=True,
        )
        if number is not None:
            review(GithubConnection(), view, root, number)
    except (WyrdError, RuntimeError) as error:
        print(f"review       FAILED for {REPOSITORY}: {error}", file=sys.stderr, flush=True)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
