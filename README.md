# Run prepared Codex tasks overnight and see which ones need your attention.

![An owl keeps watch over three glowing computers under a crescent moon.](assets/banner.jpg)

Night Shift Coordinator (`nsc`) runs a set of tasks you have already written. Each task gets its own Git worktree. The included worker prompt guides Codex through implementation, validation, pull request review and merge when your repository allows it.

## Install

On macOS or Linux with Homebrew, install the CLI from the public tap.

```sh
brew install nanomader/tap/night-shift-coordinator
nsc --version
```

The formula builds the tagged source with Rust. For a manual installation with Rust and Cargo, run the following commands.

```sh
git clone https://github.com/nanomader/night-shift-coordinator.git
cd night-shift-coordinator
cargo install --path . --locked
nsc --help
```

You also need Git, Codex CLI with App Server support, and GitHub access for the pull request, review and merge steps in the [worker prompt](NSC_PROMPT.md).

## Run your first batch

1. In the target repository, put each task in its own Markdown file under `slices/`. Give the worker a change it can verify. For example, `slices/01_cli_help.md` might say “Add a usage example to the help for the export command. Check that the example runs against the sample project. Leave the export format unchanged.”
2. Commit the task files and get them onto `origin/main`. The coordinator discovers filenames in your checkout. Workers read the versions in the fetched commit.
3. From the root of the target repository, start the batch.

```sh
nsc run slices/
```

| If your tasks… | Run |
| --- | --- |
| Can land independently | `nsc run slices/` |
| Must land in a particular order | `nsc run waves/ --schedule wave-dirs` with a `batchNN_name` folder for each group |
| Already span several ordered groups | `nsc run program/ --schedule wave-roots` with a `waveNN_name` folder for each group of batches |

Up to three tasks run at once within a batch. In ordered runs, every task in one batch must report a merge that the coordinator can verify before the next batch starts. Use `nsc debug` in place of `nsc run` to see worker progress.

## Read the result

Look for `needs attention` beside a task name. The output shows the worker's result or the cause of the failure. A flat run finishes the other independent tasks and exits with status 1 if any task needs attention. In an ordered run, a failed batch stops the schedule.

Each launched task has a record under `.nsc/recovery/` with the worktree path and, once Codex has created a thread, its ID. To continue a session manually, open the recorded worktree and run the following command.

```sh
codex resume <thread_id>
```

<details>
<summary>Scheduling examples, worker settings and recovery reference</summary>

### Ordered Wave-Dirs

Use this when later work must wait for earlier work to land on `main`:

```text
repo_materials/night_shift_batches/validation_entrypoint_wave2_php/
  README.md
  batch02_php_vendor_bin_phpunit/
    01_vendor_bin_phpunit.md
  batch03_composer_test_phpunit/
    01_composer_test_phpunit.md
```

```bash
nsc run repo_materials/night_shift_batches/validation_entrypoint_wave2_php/ --schedule wave-dirs
```

Wave-dir rules:

- each immediate child directory is one wave-dir
- names must match `batchNN_name`
- numbering must be contiguous inside that root
- sibling wave-dirs run one at a time in numeric order
- slices inside one wave-dir still use flat-batch behavior
- NSC fetches `origin/main` before each next wave-dir
- the next wave-dir unlocks only after every slice reports merged success and
  the reported merge SHA verifies on fetched `origin/main`

### Ordered Wave-Roots

Use this when you already have several separately prepared wave roots:

```text
repo_materials/night_shift_batches/validation_entrypoint_program/
  README.md
  wave03_ruby/
    batch01_bundle_exec_rspec/
      01_bundle_exec_rspec.md
    batch02_bin_rspec/
      02_bin_rspec.md
  wave04_ruby_minitest_family/
    batch01_bin_rails_test/
      01_bin_rails_test.md
  wave05_elixir/
    batch01_mix_test/
      01_mix_test.md
```

```bash
nsc run repo_materials/night_shift_batches/validation_entrypoint_program/ --schedule wave-roots
```

Wave-root rules:

- each immediate child directory is one wave root
- names must match `waveNN_name`
- numbering must be contiguous inside that root
- sibling wave roots run one at a time in numeric order
- each wave root reuses existing `wave-dirs` behavior unchanged

## Core Contract

These rules define the shipped behavior:

- the current working directory must be the target repository root
- the supplied target path must resolve inside that repository
- NSC force-fetches `origin/main`, resolves an exact base SHA, and creates
  worktrees from that frozen execution truth
- prepared slice files must already exist on the repository state NSC executes
  from
- NSC lists wave roots and their batches as it enters each level. It fixes
  the list of task files when it enters a batch, before launching any worker
- the next ordered batch starts at the same commit used to verify the previous
  batch, including when the next batch belongs to another wave root
- `NSC_RESULT:` lines are authoritative for ordered unlock behavior
- `NSC_PROGRESS:` and `NSC_EVENT:` lines are informational only
- NSC does not copy or rewrite slice files to compensate for incomplete input

## Slice Input Rules

NSC keeps slice input intentionally light.

- one slice is one markdown file
- flat mode treats every non-empty `*.md` file in the target folder as a slice
  candidate
- unreadable or empty slice files fail fast before launch
- each candidate must also be a regular file containing at least one byte in
  the fetched commit. A missing path, empty file, directory or symbolic link
  there stops the entire batch before any worker starts

Minimal slice example:

```md
# 01_auth_cleanup

Implement the auth cleanup described here.

- stay within this slice
- do not widen scope
- stop and report if a missing architecture decision blocks the work
```

## Built-In Prompt Contract

NSC ships with one built-in single-slice prompt in [NSC_PROMPT.md](NSC_PROMPT.md).

By default, NSC:

- uses that built-in prompt
- uses the model and shell environment policy from your Codex configuration
- sets reasoning effort to `high`
- passes the assigned slice file path as a repo-relative path
- tells the worker to read that exact slice file before acting
- follows a bounded single-slice workflow with planning, implementation,
  validation, PR creation, explicit Codex review request, review polling, and
  merge gating

The prompt includes its planning and implementation instructions. The named
workflow skills are optional.

That default flow assumes the target repository environment can create pull
requests, post `@codex review` on the PR, inspect GitHub Codex review state,
and merge when the repo workflow allows it.

You can replace the built-in prompt with:

```bash
nsc run <target-root> --prompt-template <path>
nsc debug <target-root> --prompt-template <path>
```

If you use a custom prompt with ordered scheduling, it still needs to satisfy
the result-marker contract below.

If your environment does not provide that GitHub workflow capability, use
`--prompt-template` and supply a prompt that matches the repository's actual
review and merge process.

### Result Markers

Required machine-readable lines for merged success:

```text
NSC_RESULT: MERGED_SUCCESS
NSC_MERGED_MAIN_SHA: <40-hex-sha>
NSC_PR: <positive PR number>
```

Common non-success lines:

```text
NSC_RESULT: MANUAL_FOLLOWUP
NSC_RESULT: BLOCKED
NSC_RESULT: STOPPED
```

### Debug Markers

The built-in prompt may emit these progress markers:

```text
NSC_PROGRESS: PLANNING
NSC_PROGRESS: IMPLEMENTING
NSC_PROGRESS: WAITING_FOR_REVIEW
NSC_PROGRESS: FIXING_REVIEW_FINDINGS
NSC_PROGRESS: WAITING_FOR_MERGE
```

NSC also recognizes these workflow-event markers in debug output:

```text
NSC_EVENT: REVIEW_POLLING_STARTED
NSC_EVENT: REVIEW_RETRY_POSTED
NSC_EVENT: FOLLOWUP_PUSHED
NSC_EVENT: MERGE_STARTED
```

`NSC_PROGRESS:` and `NSC_EVENT:` do not affect scheduling semantics.

## Runtime Output

`nsc run ...` keeps output quieter.
`nsc debug ...` adds lifecycle, phase, and workflow-event lines while a slice
is still running.

Typical normal output:

```text
Night Shift Coordinator v0.2.0

Found 5 slices in folder
Starting 3 slices: 01_auth_cleanup, 02_docs_pass, 03_runner_fix

[03_runner_fix] finished normally
  result: merged_success pr=42 merged_main_sha=0123456789abcdef0123456789abcdef01234567
  final_message: done
[02_docs_pass] needs attention
  reason: codex app-server run timed out after 28800 seconds
  thread_id: thread-123
  worktree: /repo/.nsc/worktrees/20260412-220501/02_docs_pass
```

Typical debug output:

```text
Night Shift Coordinator v0.2.0

Found 1 slices in folder
Starting 1 slices: 01_vendor_bin_phpunit

[01_vendor_bin_phpunit] starting
[01_vendor_bin_phpunit] running
  thread_id: thread-123
  worktree: /repo/.nsc/worktrees/20260412-220501/01_vendor_bin_phpunit
[01_vendor_bin_phpunit] phase: planning
[01_vendor_bin_phpunit] phase: implementing
[01_vendor_bin_phpunit] phase: waiting for review
[01_vendor_bin_phpunit] event: review polling started
```

Operator-facing meanings:

- `finished normally` indicates a reported merge or a completed turn that supplied
  no result markers. In flat mode, inspect the final message for the outcome of
  a turn without markers. Only ordered runs verify merge ancestry.
- `needs attention` identifies a worker that reported `BLOCKED`, `STOPPED` or
  `MANUAL_FOLLOWUP`, a malformed merge report, or a launch or runtime failure.
- `Starting wave-dir` / `Wave-dir finished` / `Wave-dir stopped`: ordered
  `wave-dirs` progress
- `Starting wave root` / `Wave root finished` / `Wave root stopped`: ordered
  `wave-roots` progress
- `Fatal startup failure`: NSC rejected the initial target before launching
  anything
- `Run stopped`: a later internal failure stopped the run after startup had
  already succeeded

## Runtime Files And Recovery

NSC creates repo-local runtime files under `.nsc/`:

```text
.nsc/
  worktrees/
    <run_scope>/
      <slice_label>/
  recovery/
    <run_scope>/
      <slice_label>.json
```

Recovery JSON stays intentionally small. It stores:

- `slice_file_path`
- `worktree_path`
- `thread_id`
- `status`
- optional `reason` with the diagnostic for `attention_needed`
- optional `progress` as the last observed informational progress marker
- optional `progress_updated_at` for the last observed progress marker change
- optional `result`
- optional `pr_number`
- optional `merged_main_sha`
- optional `completed_at` for terminal slice outcomes, including terminal
  `needs attention` states

This is for manual recovery only. It is not a restart system.

A completed turn has status `finished_prompt_owned`. Check its `result` to see
whether it merged or needs further work. A launch failure, timeout, or malformed
result has status `attention_needed` with a reason and a completion time.
`progress` records the last phase the worker reported. It can still say
`waiting_for_merge` after completion.

NSC replaces each recovery record atomically so another process can read it
while the run is active. Codex stores the thread history needed for manual
recovery. A failure before Codex creates a thread has no thread ID.

## Failure Model

Startup failures include:

- invalid target directory
- no slice candidates or no ordered children in the chosen mode
- unreadable or empty slice files
- prepared slice files missing from the execution base
- malformed wave-dir or wave-root naming
- numbering gaps in ordered modes

Mid-run attention states include:

- a startup stage (`initialize`, `thread/start` or `turn/start`) takes over 15 minutes
- a running turn produces no protocol notifications for 15 minutes or exceeds eight hours
- Codex rejects a request, reports a failed turn, or exits unexpectedly

If NSC cannot create a later worktree, it stops launching queued work and waits
for active workers to finish before returning the error.

Ordered modes stop before the next unit starts if the current unit does not
satisfy the merged-success contract.

A flat batch exits with status 0 when all workers finish successfully. A
custom prompt may finish a flat task without result markers. A worker that
explicitly reports a stop or requires attention makes the batch exit with
status 1. Ordered runs also require a complete merge report for every task.

## Current Limits

NSC v1 is intentionally narrow:

- max parallel slices is hardcoded to `3`
- no dependency graph
- no overlap scheduler
- no TUI
- no automatic retry
- no dynamic refill after startup
- no supervisor restart or run resume
- no hidden GitHub or merge orchestration beyond the built-in prompt contract

NSC also does not:

- decide whether slices are logically safe together
- infer wave structure from arbitrary folder names
- judge whether an implementation is semantically correct
- replace repo-specific workflow rules

## Development

Useful local commands:

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```

</details>

[Contributing](CONTRIBUTING.md) · [Apache 2.0 license](LICENSE)
