# Experiment workspace design preview

This standalone React prototype reads a snapshot of the local development tenant's
`churn-forecast` sweep. Its filters, sorting, pagination and comparisons operate
on the three captured Runs. Production data access and routes are unchanged.
Links to existing Cards open the local Wyrd UI on port 3000.

## Review locally

With the development server populated by the three-trial example and the UI
dependencies installed, run these commands from the Wyrd root.

```bash
preview=changes/active/verification-agent-evidence-context/design/react-prototype
mise exec -- target/dev/wyrd-example-py-venv/bin/python "$preview/snapshot.py"
mise exec -- node "$preview/build.mjs"
mise exec -- python3 -m http.server 4173 --bind 127.0.0.1 --directory "$preview/dist"
```

Open [the preview](http://127.0.0.1:4173/). The snapshot and build output are
local and ignored by Git. Rebuild after changing the source. Refresh the snapshot
after restarting the development stack so the exact Card links stay current.
