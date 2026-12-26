---
name: wyrd-design
description: Agree on a Wyrd outcome, scope and material decisions with the maintainer before specification.
---

# Wyrd Design

Start with the user's proposed outcome. Apply `AGENTS.md` and the
[shared workflow](../../../changes/spec-driven-development.md#design-to-observable-proof).
Trace one real input through the current owner and consumer. Explain
what already works, what fails and what the user will experience after
the change. Consider deletion or reuse before adding responsibilities.

Use [scope classification](../../../changes/spec-driven-development.md#change-artifact-lifecycle)
to find the existing packet. For a broad initiative, record shared decisions
and recommend the next change. Wait for selection before opening it.
For a selected change, work in `changes/active/<slug>/design/notes.md`.
Use one conversational agent by default.

Explain the smallest viable approach, the first useful result, exclusions
and evidence that would disprove it. Identify what must remain true during
integration, activation and release. Explain any atomic cutover. Compare
viable alternatives on the same constraints. Separate measurements from
estimates and state what would settle a consequential unknown.

Apply [scope discipline](../../../changes/spec-driven-development.md#scope-discipline).
Ask for decisions only where the answer changes the outcome or its
boundaries. Record the user's choice, including any conflict with a
standard. Keep notes concise and remove superseded proposals.

Keep `Status: exploring` until the user agrees and material choices are
settled. Then mark `Status: finalized` and report the path and decision.
Design alone grants no experiments, implementation, branch changes,
staging or commits. Continue to specification only when requested.
