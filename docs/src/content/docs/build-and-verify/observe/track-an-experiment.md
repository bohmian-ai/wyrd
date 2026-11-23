---
title: Track an experiment
browserTitle: Track training runs and their metrics | Wyrd
description: Record a training Run's parameters, metrics, and outputs from Python, Rust, or TypeScript, then read the Run back.
pillar: wyrd
section: Build and verify
topic: Observe
order: 4
---

Record each training attempt as a Run of an Experiment: the settings it used, the metrics it produced at each step, and the files it wrote. You can then read any Run back and compare it with the others.

You need a running server from [Set up Wyrd](/get-started/setup/).

## 1. Record a Run

Save the program and run it:

<LangTabs langs={['python', 'rust', 'typescript']}>
<LangTab lang="python">

<CodeFromFile file="examples/track-an-experiment/train.py" lang="python" title="train.py" />

```bash
uv run train.py
```

</LangTab>
<LangTab lang="rust">

<CodeFromFile file="examples/track-an-experiment/train.rs" lang="rust" title="src/main.rs" />

```bash
cargo run
```

</LangTab>
<LangTab lang="typescript">

<CodeFromFile file="examples/track-an-experiment/train.ts" lang="typescript" title="train.ts" />

```bash
node train.ts
```

</LangTab>
</LangTabs>

The program prints the Run it finished:

```text
finished: Run <run-id>
```

If your training code raises an error inside the block (or the `withRun` callback), the Run ends `failed`, and your error still reaches your code.

## 2. Read the Run back

```bash
wyrd experiment get <run-id>
```

The answer lists the Run's `parameters`, the latest `loss` under `metrics`, and `"recording": "complete"` once every recorded value has arrived. To see each loss sample in step order, run `wyrd experiment metrics <run-id> loss`.

## If it fails

| You see | Fix |
| --- | --- |
| `WYRD_CLIENT_401_NO_CREDENTIALS` | Run the program in the terminal where you set up Wyrd, or run `wyrd auth login` |
| `WYRD_EXPERIMENT_409_PARAMETER_CONFLICT` | A parameter name already has a different value in this Run; use a new name or start a new Run |
| `"recording": "pending"` | Some values are still arriving; read the Run again |

## Next

Every command and its options are in [Experiment commands](/reference/experiment-commands/).
