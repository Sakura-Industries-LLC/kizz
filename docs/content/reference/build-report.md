+++
title = "The kizz build records"
weight = 6
+++

This page describes every record and field written by `kizz build --json` and `kizz build --output`.

## Overview

The records use JSON Lines: one JSON object per line, each with a `type` field.
`kizz build --json` writes them to standard output instead of text, and `kizz build --output=<file>` writes them to a file,
as described in [the command line](@/reference/command-line.md#kizz-build).
They reflect the same build as the text output, so their statuses and counts match the progress lines and the final summary line.

Records appear in this order:

1. One `build` record.
2. For each task run that executed, in the order the runs finished: its `task` record,
   followed by a `step` record for each fetch that changed files and for each step (including cached ones).
   Each `step` record for a step that ran is followed by an `input` record for each changed input in its reasons.
3. For each fully cached task, in build order: its `task` record with status `unchanged`,
   followed by a `step` record for each of its steps with status `cached`.
4. One `failure` record for each task still failing when the build ends, in the order the tasks failed in the last pass.
5. One `warning` record for each kind of warning that occurred, in the order of the warning lines.
6. One `summary` record, always on the last line.

Every selected task gets a `task` record regardless of `--verbose`, except in an interrupted build,
where tasks the build never reached are omitted.
If a build fails because kizz cannot use its cache, it does not write any records:
`--json` leaves standard output empty and writes the error to standard error.
Every record includes all fields for its type in the order listed on this page; fields without a value are `null`.
When a field holds an array of objects, such as `input.fields`, its nested members are documented as `input.fields[].name`.
Durations are in seconds with three decimal places (for example, `41.200`).
New fields or record types may be added without incrementing `version`;
changing a field's meaning or removing a field increments it.

## `build` records

The first record of every build.

### `build.type`

`"build"`.

### `build.format`

Format name: `"kizz-build"`.

### `build.version`

Format version: `1`.

### `build.targets`

The selected tag expression (for example, `"ci"` or `"fix+ci"`).

## `task` records

Represents one run of a task that executed (matching its task progress line), or a fully cached task.

### `task.type`

`"task"`.

### `task.task`

The task name.

### `task.file`

Path to the task's `kizz.md` relative to the current directory, as shown in progress lines.

### `task.line`

Line number of the task's opening fence.

### `task.pass`

Pass number of this run, starting at 1.
For a fully cached task, this is the pass of its latest run.

### `task.status`

Run status from the fixed vocabulary of [the progress lines](@/reference/command-line.md#output-of-a-build),
such as `"new"` or `"changed (2 read, 1 probe)"` (never a path or name), or `"unchanged"` for a fully cached task.

### `task.ok`

`false` if the run failed; `true` otherwise.

### `task.seconds`

Duration of the run: the sum of durations for its steps that ran and its fetches that changed files.
For a fully cached task, the time kizz spent on its latest run.

### `task.last_seconds`

Sum of the previous durations of the steps that ran, if every executed step has a previous duration; otherwise `null`.

## `step` records

Represents one step of a task: either a command or a fetch that changed files.
Step records immediately follow their run's `task` record.

### `step.type`

`"step"`.

### `step.task`

The task name (same as `task.task`).

### `step.file`

Path to the task's `kizz.md` (same as `task.file`).

### `step.line`

Line number of the task's opening fence.

### `step.pass`

Pass number of the run (same as `task.pass`).

### `step.step`

Step number within the run, starting at 1, or `null` for a fetch.

### `step.kind`

`"command"` for a command, or `"fetch"` for a fetch.

### `step.command`

The full command with its arguments joined by spaces (unescaped and untruncated).
For a fetch, its kind and canonical URL.

### `step.status`

Step status, matching its step line: `"cached"` for a cached step; what changed for a fetch;
`"denied"` for a step whose network call kizz blocked under [`network = False`](@/reference/starlark.md#network)
or outside its `network` allow-list.

### `step.ok`

`false` for the step that caused the run to fail; `true` otherwise.

### `step.seconds`

Duration of the command or fetch, or `null` for a cached step.

### `step.last_seconds`

Duration of the command in the cached record used for comparison, or `null` if there is no previous record.

## `input` records

Represents one changed input that caused a step to run, matching the entry in an explanation from the same model.
A step's `input` records immediately follow its `step` record, in the order they appear in its reasons.
Cached steps and steps that ran without a changed input (such as `new`) do not emit `input` records.
A step that ran because its previous run could not be cached emits one `input` record for each input that changed since that run.
These fields describe how the command used the path and what changed;
kizz never uses them to decide whether excluding a path is safe.

### `input.type`

`"input"`.

### `input.task`

The task name (same as `task.task`).

### `input.file`

Path to the task's `kizz.md` (same as `task.file`).

### `input.line`

Line number of the task's opening fence.

### `input.pass`

Pass number of the run (same as `task.pass`).

### `input.step`

Step number within the run (matching `step.step` of the preceding `step` record).

### `input.path`

Input path, formatted as in progress lines (relative to the current directory when inside it).

### `input.kind`

Primary access kind of the input (the first element of `input.kinds`): `"read"`, `"exec"`, `"list"`, `"xattr"`, `"probe"`,
`"missing"`, `"write"`, or `"unknown"`.
`"missing"` means the command probed a path that did not exist and now does; `"unknown"` means the access kinds are not known.

### `input.kinds`

All access kinds for the input, in the order `read`, `exec`, `list`, `xattr`, `probe`, `missing`, `write`, `unknown`.
`missing` and `unknown` always appear alone.
`write` appears only for a self-inflicted input or a path that was only written.

### `input.change`

Kind of change: `"content"`, `"metadata"`, `"size"`, `"permissions"`, `"owner"`, `"timestamps"`, `"type"`, `"appeared"`,
`"disappeared"`, `"entries"`, `"order"`, `"attributes"`, or `"link_target"`.

### `input.detail`

Description of the change as printed in an explanation, without the writer suffix
(for example, `"metadata only, not read, so not hashed: inode 1234 → 5678"`).

### `input.fields`

List of differing metadata fields, each with its old and new values.
Empty when the change does not report individual fields (such as `content`, `appeared`, `entries`, or `order`).

### `input.fields[].name`

Field name: `"size"`, `"modified"`, `"changed"`, `"inode"`, `"device"`, `"mode"`, `"owner"`, `"type"`, or `"target"`.

### `input.fields[].old`

Previously recorded value as a string, formatted as in explanations:
timestamps as seconds since the Unix epoch with nine decimal places, `mode` as four octal digits, and `owner` as `uid:gid`.

### `input.fields[].new`

Current value, formatted the same way as `old`.

### `input.added`

Directory entries or extended attributes that appeared, sorted by name.
Empty for any other kind of change.

### `input.removed`

Directory entries or extended attributes that disappeared, sorted by name (same format as `input.added`).

### `input.retyped`

Directory entries whose file type changed, or extended attributes whose value changed, sorted by name
(same format as `input.added`).

### `input.writer`

Who last wrote the input: the text following `"last written by"` in the explanation (for example, `"something outside kizz"`).

### `input.self_inflicted`

`true` if the change is self-inflicted (the command both writes and reads the input, or another step writes it on every build);
`false` otherwise.

## `failure` records

Represents a task still failing when the build ends, corresponding to its [failure block](@/reference/command-line.md#failures).
Tasks that failed in an earlier pass and later passed do not emit a `failure` record;
they are counted in `summary.intermediate_failures`.

### `failure.type`

`"failure"`.

### `failure.task`

The task name (same as `task.task`).

### `failure.file`

Path to the task's `kizz.md` (same as `task.file`).

### `failure.line`

Line number of the task's opening fence.

### `failure.pass`

The pass in which the task first failed with this failure.

### `failure.step`

Number of the failing step, starting at 1, or `null` if the failure did not happen in a step.

### `failure.command`

The failing command with its arguments joined by spaces, or `null` if the failure did not involve a command (such as `fail()`).
Under `--fail-unchecked`, this is the first unchecked command.

### `failure.cwd`

The command's working directory relative to the current directory, or `null`.

### `failure.exit`

The command's exit code, or `null` if a signal killed it or there is no command.

### `failure.signal`

Name of the signal that killed the command (for example, `"SIGKILL"`), or `null`.

### `failure.expect`

Exit codes accepted by the command's `expect` argument (for example, `[0]`), or `null` if `expect` did not reject the exit code.

### `failure.message`

The Starlark error message with lines joined by newlines, matching the `error:` lines of the failure block.
For a denied network call, this includes the denial and the step's network rules.

### `failure.missing`

Paths the task probed and did not find, when there are 5 or fewer; otherwise an empty array.

### `failure.missing_count`

Total number of paths the task probed and did not find.

### `failure.print`

Lines printed by the task's Starlark program via `print()` during its latest run, excluding debug lines.

### `failure.output`

The same last 40 lines of each output stream shown in the failure block
(standard output first when streams are captured separately), or `null` if there is no command.

### `failure.output_lines`

Total number of lines in the command's output, or `null` if there is no command.
Run `kizz why <file>:<line>` to view all stored lines.

## `warning` records

Represents one kind of warning, matching its warning summary line.

### `warning.type`

`"warning"`.

### `warning.kind`

Warning category, in the order of the warning lines: `"general"`
(for warnings not tied to a specific task),
then `"unchecked"`, `"lookups_refused"`, `"self_inflicted"`, `"incomplete"`, `"changed_outside"`, `"unknown_syscalls"`, `"fetch"`,
and `"remote_module"`.
A denied IPv4 or IPv6 call is a failure rather than a warning,
and a Unix socket refused by `sockets` is a soft refusal rather than a warning.

### `warning.count`

Number of warnings of this kind that occurred.

### `warning.first_file`

Path to the `kizz.md` of the first task with this warning, or `null` if not associated with a task.

### `warning.first_line`

Line number of the first task with this warning, or `null`.

### `warning.messages`

Full text of every warning of this kind.

## `summary` records

The final record of every build, matching the counts on the final summary line.

### `summary.type`

`"summary"`.

### `summary.verdict`

`"build succeeded"`, `"build failed"`, `"build did not settle"`, or `"build interrupted"`.

### `summary.tasks`

Number of selected tasks.

### `summary.failed`

Number of tasks still failing when the build ends.

### `summary.ran`

Number of tasks that ran in at least one pass.

### `summary.cached`

Number of fully cached tasks.

### `summary.intermediate_failures`

Number of tasks that failed in an earlier pass and passed later.

### `summary.seconds`

Total build duration in seconds.

### `summary.status`

Exit code of the build (for example, `0`, `1`, or `130`).
This value is determined when the build finishes, before writing records to `--output`.
If writing `--output` fails, kizz exits with `2`,
while the `summary` record already written to standard output by `--json` still reports `0`.
