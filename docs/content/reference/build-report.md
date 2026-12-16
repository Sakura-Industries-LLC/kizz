+++
title = "The kizz build records"
weight = 6
+++

This page describes the records that `kizz build --json` and `kizz build --output` write, with every field.

## Overview

The records are JSON Lines: one JSON object on each line, each with a `type`.
`kizz build --json` writes them to standard output in place of the text, and `kizz build --output=<file>` writes them to a file,
as [the command line](@/reference/command-line.md#kizz-build) says.
The records come from the same build as the text, so their statuses and counts are those of the progress lines and the final line.

The records of a build come in this order:

1. one `build` record;
2. for each run of a task that ran, in the order the runs ended, its `task` record,
   then a `step` record for each fetch that changed files and for each step, the cached ones included,
   each `step` record of a step that ran followed by an `input` record for each changed input of its reasons;
3. for each fully cached task, in the order of the build, its `task` record, with the status `unchanged`,
   then a `step` record for each of its steps, with the status `cached`;
4. a `failure` record for each task failing when the build ends, in the order the tasks failed in the last pass;
5. a `warning` record for each kind of warning that occurred, in the order of the warning lines;
6. one `summary` record, always the last line.

So every selected task has a `task` record, whatever `--verbose` says, except in an interrupted build,
where a task that the build never reached has none.
A build that ends because kizz cannot use its cache writes no record, so `--json` then leaves standard output empty,
and kizz's error is on standard error.
Every record holds every field of its type, in the order this page lists them; a field without a value is `null`.
A field that holds objects, such as `input.fields`, lists their members as `input.fields[].name`.
Times are in seconds, with three decimals, such as `41.200`.
A new field or record type may appear without a new `version`; a field that changes its meaning or disappears raises it.

## `build` records

The first record of every build.

### `build.type`

`"build"`.

### `build.format`

The name of the format: `"kizz-build"`.

### `build.version`

The version of the format: `1`.

### `build.targets`

The target expression, as given on the command line, such as `"ci+check"`.

## `task` records

One run of a task that ran, as its task line shows it, or a fully cached task.

### `task.type`

`"task"`.

### `task.task`

The task's name: its `name=`, else its heading, else its `kizz.md` and line.

### `task.file`

The path of the task's `kizz.md`, relative to the current directory, as the progress lines show it.

### `task.line`

The line of the task's opening fence.

### `task.pass`

The pass of the run, counting from 1; for a fully cached task, the pass of its latest run.

### `task.status`

The status of the run, from the fixed vocabulary of [the progress lines](@/reference/command-line.md#output-of-a-build),
such as `"new"` or `"changed (2 read, 1 probe)"`, never a path or a name; `"unchanged"` for a fully cached task.

### `task.ok`

`false` when the run failed, `true` otherwise.

### `task.seconds`

The time of the run: the sum of the times of its steps that ran and of its fetches that changed files; for a fully cached task,
the time kizz spent on its latest run.

### `task.last_seconds`

The sum of the last times of the steps that ran, when every one of them has one, else `null`.

## `step` records

One step of a task: a command, or a fetch that changed files.
The step records of a run follow its `task` record.

### `step.type`

`"step"`.

### `step.task`

The task's name, as `task.task`.

### `step.file`

The path of the task's `kizz.md`, as `task.file`.

### `step.line`

The line of the task's opening fence.

### `step.pass`

The pass of the run, as `task.pass`.

### `step.step`

The number of the step in the run, counting from 1; `null` for a fetch.

### `step.kind`

`"command"` for a command, or `"fetch"` for a fetch.

### `step.command`

The command, its arguments joined with spaces, whole, neither escaped nor cut; for a fetch, its kind and canonical URL.

### `step.status`

The status of the step, as its step line shows it: `"cached"` for a step that came from the cache; for a fetch, what it changed;
`"denied"` for a step whose network call kizz denied,
under [`network = False`](@/reference/starlark.md#network) or outside the rules of its `network` list.

### `step.ok`

`false` for the step at which the run failed, `true` otherwise.

### `step.seconds`

How long the command ran, or the fetch took; `null` for a step that came from the cache.

### `step.last_seconds`

How long the command ran in the record that the cache check compared it with; `null` when there is none.

## `input` records

One changed input of a step that ran because of it, as the entry of an explanation shows it, from the same model.
The input records of a step follow its `step` record, one for each changed input of its reasons, in their order.
A step that came from the cache, or that ran for a reason that names no changed input, such as `new`, has none;
a step that ran because its previous run could not be cached has one for each input that changed since that run.
Kizz never decides from these fields whether excluding a path is safe; they say how the command used it and what changed.

### `input.type`

`"input"`.

### `input.task`

The task's name, as `task.task`.

### `input.file`

The path of the task's `kizz.md`, as `task.file`.

### `input.line`

The line of the task's opening fence.

### `input.pass`

The pass of the run, as `task.pass`.

### `input.step`

The number of the step in the run, as `step.step` of the step record it follows.

### `input.path`

The path of the input, as the progress lines show paths: relative to the current directory when under it.

### `input.kind`

The summary kind of the input, the first of `input.kinds`: `"read"`, `"exec"`, `"list"`, `"xattr"`, `"probe"`, `"missing"`,
`"write"` or `"unknown"`.
`"missing"` is a path that the command looked for and did not find, and that now exists;
`"unknown"` is an input whose access kinds are not known.

### `input.kinds`

Every kind of the input, strings in the order `read`, `exec`, `list`, `xattr`, `probe`, `missing`, `write`, `unknown`.
`missing` and `unknown` are always alone, and `write` is listed only for a self-inflicted input or one that was only written.

### `input.change`

The kind of change: `"content"`, `"metadata"`, `"size"`, `"permissions"`, `"owner"`, `"timestamps"`, `"type"`, `"appeared"`,
`"disappeared"`, `"entries"`, `"order"`, `"attributes"` or `"link_target"`.

### `input.detail`

The text of the change as an explanation prints it, without the writer,
such as `"metadata only, not read, so not hashed: inode 1234 → 5678"`.

### `input.fields`

The fields that differ, one object for each, with their old and new values; empty when the change has no such field,
as for `content`, `appeared`, `entries` or `order`.

### `input.fields[].name`

The name of the field: `"size"`, `"modified"`, `"changed"`, `"inode"`, `"device"`, `"mode"`, `"owner"`, `"type"` or `"target"`.

### `input.fields[].old`

The recorded value, as a string, as the explanation writes it: times in seconds since the Unix epoch with nine decimals,
`mode` as four octal digits, `owner` as `uid:gid`.

### `input.fields[].new`

The current value, written as `old` is.

### `input.added`

The entries of a listed directory, or the extended attributes, that appeared, every one, in the order of their names;
empty for any other change.

### `input.removed`

The entries or the extended attributes that disappeared, as `input.added` lists them.

### `input.retyped`

The entries whose type changed, or the extended attributes whose value changed, as `input.added` lists them.

### `input.writer`

Who last wrote the input: the text that follows "last written by" in the explanation, such as `"something outside kizz"`.

### `input.self_inflicted`

`true` when the change is self-inflicted: the command writes the input and also reads it, or another step writes it on every build;
`false` otherwise.

## `failure` records

One task failing when the build ends: what its [failure block](@/reference/command-line.md#failures) shows.
A task that failed and passed later has none, and counts in `summary.intermediate_failures`.

### `failure.type`

`"failure"`.

### `failure.task`

The task's name, as `task.task`.

### `failure.file`

The path of the task's `kizz.md`, as `task.file`.

### `failure.line`

The line of the task's opening fence.

### `failure.pass`

The pass in which the task first failed as it fails now.

### `failure.step`

The number of the failing step, counting from 1, or `null` for a failure without one.

### `failure.command`

The failing command, its arguments joined with spaces, or `null` for a failure without a command, such as `fail()`.
With `--fail-unchecked`, the first unchecked command.

### `failure.cwd`

The command's working directory, relative to the current directory, or `null`.

### `failure.exit`

The command's exit code, or `null` when a signal killed it or there is no command.

### `failure.signal`

The name of the signal that killed the command, such as `"SIGKILL"`, or `null`.

### `failure.expect`

The exit codes that the command's `expect` accepts, such as `[0]`, or `null` when no `expect` rejected it.

### `failure.message`

The Starlark error, its lines joined with newlines, as the block's `error:` lines show it; for a denied network call,
the denial and the step's network rules.

### `failure.missing`

The paths that the task looked for and did not find, when there are 5 or fewer, else an empty array.

### `failure.missing_count`

How many paths the task looked for and did not find.

### `failure.print`

The lines that the task's program printed in its latest run with `print()`, the debug ones excepted.

### `failure.output`

The same last 40 lines of each output stream of the command as the block shows, standard output first for split capture;
`null` without a command.

### `failure.output_lines`

How many lines the command's output holds in all, or `null` without a command;
`kizz why <file>:<line>` shows them all when they were stored.

## `warning` records

One kind of warning, as its warning line counts it.

### `warning.type`

`"warning"`.

### `warning.kind`

The kind, in the order of the warning lines: `"general"` for the warnings that belong to no task, then `"unchecked"`,
`"connections"`, `"self_inflicted"`, `"incomplete"`, `"changed_outside"`, `"unknown_syscalls"`, `"fetch"` and `"remote_module"`.
`"connections"` counts only Unix socket connections; a denied IPv4 or IPv6 call is a failure, not a warning.

### `warning.count`

How many warnings of the kind occurred.

### `warning.first_file`

The path of the `kizz.md` of the first task of the kind, or `null` when none is known.

### `warning.first_line`

The line of the first task of the kind, or `null`.

### `warning.messages`

Every warning of the kind, whole.

## `summary` records

The last record of every build: the counts of the final line.

### `summary.type`

`"summary"`.

### `summary.verdict`

`"build succeeded"`, `"build failed"`, `"build did not settle"` or `"build interrupted"`.

### `summary.tasks`

The number of selected tasks.

### `summary.failed`

The number of tasks failing when the build ends.

### `summary.ran`

The number of tasks that ran in any pass.

### `summary.cached`

The number of fully cached tasks.

### `summary.intermediate_failures`

The number of tasks that failed in a pass and passed later.

### `summary.seconds`

How long the build took.

### `summary.status`

The exit status of the build, such as `0`, `1` or `130`.
It is decided when the build ends, before the records are written to the `--output` file: when that file cannot be written,
kizz exits with 2, and the `summary` record on standard output of `--json` still holds `0`.
