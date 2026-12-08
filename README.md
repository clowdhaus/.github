# .github
Default GitHub files for clowd.haus org


## Rerun runner loss

A reusable workflow that reruns the failed jobs of a run when, and only when, every
failed job lost its spot runner (never a failure on its merits, never a timeout, at
most two reruns, only the newest run of the branch, never a fork's run). The decision
is the `rerun-runner-loss` crate here.

A repository calls it from a `workflow_run` workflow naming the workflows to watch.
Pin `uses:` to a full commit sha taken from this repository's `main`; the called workflow
builds the decision from that same commit. Never use a branch or a tag: whoever can push
there would run code with `actions: write` in every caller. `sweep-job` is optional: the name of a job that fails
beside any lost job (a gate sweep) and is not a failure on its merits.

```yaml
name: Rerun runner loss

on:
  workflow_run:
    workflows: [CI]
    types: [completed]

permissions:
  contents: read
  actions: write
  checks: read

jobs:
  rerun:
    if: >-
      github.event.workflow_run.conclusion == 'failure'
      && github.event.workflow_run.run_attempt < 3
      && github.event.workflow_run.head_repository.full_name == github.repository
    uses: clowdhaus/.github/.github/workflows/rerun-runner-loss.yml@<full sha>
    with:
      sweep-job: gate sweep
```

The same caller as a file is `examples/rerun-runner-loss.yml`.
