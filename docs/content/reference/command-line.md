+++
title = "Command line"
weight = 1
+++

This page lists every command of `kizz` and every option, with what each does, its default, and its exit statuses.

## Overview

```text
kizz [--color=<auto|always|never>] [--banner] [-v] <command> ...
```

These are the commands:

* [`kizz build`](#kizz-build) runs tasks matching one or more build tags.
* [`kizz why`](#kizz-why) explains why each command in the most recent build ran or was cached.
* [`kizz list`](#kizz-list) lists runnable tasks and build tags discovered under the current directory.
* [`kizz cache clean`](#kizz-cache-clean) and [`kizz cache reset`](#kizz-cache-reset) clean up the cache,
  and [`kizz cache optimize`](#kizz-cache-optimize) compacts it.
* [`kizz execute`](#kizz-execute) runs any program under the tracer and writes a report of what it touched.
* [`kizz run`](#kizz-run) runs one runnable task by name.
* [`kizz completions`](#kizz-completions) prints shell tab-completion scripts for bash, zsh, and fish.
* [`kizz skill`](#kizz-skill) prints the agent skill for kizz, and `--install` writes a stub of it into a skills directory.
* [`kizz graph`](#kizz-graph) and [`kizz image`](#kizz-image) are planned: they are parsed, but not implemented yet.

Each section below gives a command's synopsis, options, positional arguments, output, exit statuses, and examples.
The examples use the `kizz.md` below in `/tmp/ref/demo`, alongside a `notes.txt` file containing `one two three`.
Process IDs shown are illustrative.

````markdown
# Hello

## Count the words

```starlark count tags=[ci] runnable
env.inherit("PATH")
count = run("wc", "-w", "notes.txt", expect=[0])
fs.write("out/count.txt", count.stdout)
```

## Greet

```starlark greet runnable
env.inherit("PATH")
who = task.args[0] if task.args else "world"
run("echo", "hello,", who, expect=[0])
```
````

Kizz writes the lines of its commands to standard output, and its errors, warnings and questions to standard error;
the failures and warnings of a build are reported on standard output, once, when it ends.
A line that a task program prints with [`print(..., debug=True)`](@/reference/starlark.md#debug) goes to standard error at once.
An error starts with `error:` and a warning with `warning:`.
Outside a build, warnings are repeated in a summary at the end.
A write that fails, such as one to a closed pipe, is dropped, and kizz goes on with the exit status that its work gives.

Exit statuses that the commands share:

* 0 on success;
* 1 when a task fails, for `kizz build` and `kizz run`, also when kizz denied a network call of a command;
* 2 for a command-line error, a configuration error in a `kizz.md`, a cache that cannot be used, and the planned commands;
* 130 when Ctrl-C interrupts `kizz build` or `kizz run`.

`kizz execute` exits with the status of the program it runs instead, as [its section](#kizz-execute) says.

## `kizz` and its global options

The global options work with every command.
They may come before the command or among the command's own options and arguments, but not after `--`.

```text
kizz [--color=<auto|always|never>] [--banner] [-v] <command> ...
kizz --help
kizz --version
```

A command line that does not parse, such as one with an unknown command or option, prints `Error:` and what is wrong,
and exits with 2.
Without a command, `kizz` prints `Error: expected` and `` `COMMAND ...` ``, and exits with 2.

### `--color`

Whether kizz styles its own output with color and bold text: `--color=auto`, `--color=always` or `--color=never`.
`--color auto`, with a space, works too, and any other value is a command-line error.

* `auto`, the default, styles both standard output and standard error only when standard output is a terminal
  and `NO_COLOR` is unset; standard error follows standard output, whether or not it is a terminal itself.
  The other variables keep their effect, decided for standard output: `TERM` unset or `dumb`, or `CLICOLOR` set to `0`,
  turns color off, and `CLICOLOR_FORCE` set to anything but `0` styles both streams, terminal or not, whatever the others say.
  [Environment variables](@/reference/environment.md) describes each variable.
* `always` styles both streams, whatever the variables say and wherever the output goes, `NO_COLOR` included.
* `never` styles neither stream.

The option changes only how kizz prints its own lines: the output of commands and the lines of task programs are not styled.
Styled, a build shows `OK` in green and `FAIL` in red, each status in the color of its kind, `file:line` and times dim,
warning lines in yellow, and the header of each failure block bold, with `FAIL` in bold red.

The option does not decide the banner or the live status line of `kizz build`, which need a terminal and not color:
`--color always` on a pipe prints neither, and `--color never` on a terminal prints both.

### `--banner`

Show the ASCII startup banner when writing to a terminal.
Off by default.

### `-v`, `--verbose`

Prints more detail; it is off by default.

* `kizz build` also prints the line of each fully cached task, with status `unchanged`, in place of counting them,
  and the line of each cached step of a task that ran, with status `cached`.
  For each step that runs, it prints `task  step N  command  started` when the step starts; when the step ends, its step line,
  the detail of its status, the step's [`inline_shell_reason`](@/reference/starlark.md#inline-shell-reason) when it gave one,
  as `inline shell reason: <text>`, the names its command looked up and the calls that kizz refused softly,
  then its captured output in one piece, each line prefixed with `task: `.
  Each name looked up has one line, `looked up <name>: <addresses>`, `no address`, or `refused, <reason>`,
  followed by `(N lookups)` when it was looked up more than once, as [`kizz why`](#kizz-why) shows it.
  A command that looked up more than 1024 distinct names has 1024 such lines and one more,
  `+N more lookups of names past the first 1024`, which counts each lookup of a name that the record does not keep.
  Each call refused softly, such as a `connect` to port 853, has one line, `refused softly: <target>: <kind>`;
  a Unix socket path that kizz resolved to another path for a `sockets` pattern list shows both,
  such as `refused softly: unix /tmp/link.sock (resolved to /run/s.sock): Unix socket not allowed`.
  A step from the cache has none of these lines.
  When the run of a task ends, the lines its program printed with `print()`, with the same prefix, then the task line.
  Without `--verbose`, a build shows no command output and no `print()` line, except in the block of a failing task.
* `kizz build` prints the detail of each status, its reason and its list, once, under the line that carries the status,
  as [Details](#details) describes; a list longer than 20 shows its first 20 and `… and N more`.
  Without `--verbose`, a progress line shows only the short status.
* `kizz build`, `kizz run` and `kizz why` show the values of environment variables and `stdin` text in their reasons.
  Without `--verbose`, a reason names each variable that changed but not its value, because values can be secrets.
* `kizz why` also shows the recorded machine state of every part, not only of the parts that each step names,
  and the whole stored output of every step, not only its number of lines.
* `kizz run` also prints `inline shell reason: <text>` under the line of each step that runs
  and gave an [`inline_shell_reason`](@/reference/starlark.md#inline-shell-reason).

The other commands print the same with or without it.

### `-h`, `--help`

Prints the list of commands and the global options to standard output, and exits with 0; no command runs.
Each command also has its own `-h` and `--help`, such as `kizz build --help`.

### `-V`, `--version`

Prints kizz's version, such as `Version: 0.0.9`, to standard output, and exits with 0; no command runs.
It works only before a command.

## `kizz build`

Runs the tasks of the given targets that kizz discovers in the current directory and below, tracing and caching every command.

```text
kizz build [--explain] [--cache-unknown-syscalls] [--fail-unchecked] [--offline] [--dns-server=<spec>]...
           [--json] [--output=<file>] [--no-preload] [--no-save-preload] [--max-passes=<N>]
           [--sequential | --parallel] <targets>
```

1. Without a target, `kizz build` discovers the tasks, prints an error that lists the available targets, and exits with 2.
2. It takes the cache lock for a moment, not for the whole build.
   While another kizz command holds it, `kizz build` prints `waiting for the kizz cache, which is in use by` and the holder,
   and waits.
   Under the lock it merges into the cache the results that crashed builds and runs left behind,
   as described [below](#the-clone-and-the-merge), copies the cache database into a clone of its own under `<cache>/clones/`,
   and releases the lock.
3. It opens its clone, discovers every `kizz.md` under the current directory, and selects the tasks of the targets.
   It reads the [`.kizz.json`](@/reference/kizz-json.md) of the current directory, if there is one,
   for the order of the tasks that the cache does not know yet.
4. It runs the selected tasks in passes until a pass runs no command and no task program changes a file,
   as [the kizz.md page](@/guide/kizz-md.md) explains.
   A failed task does not stop the build: every pass tries every selected task.
   Every result goes to its clone; other builds and runs, and `kizz why`, do not see it yet.
5. When the build succeeded, it saves the learned order in `.kizz.json` if the order differs from the file's.
6. It prints the line that counts the fully cached tasks, the failure blocks, the warnings, and the final line,
   and writes the records file that `--output` names.
7. It takes the cache lock again, merges its clone into the cache, deletes the clone, compacts the database when that is due,
   and releases and deletes the lock file.
   A build interrupted with Ctrl-C merges too.
   A notice about the merge therefore comes after the final line, on standard error.

A configuration error in any `kizz.md` under the current directory stops the build before any task runs.
A target that selects no task is a warning, printed whole before the final line, that lists the available targets,
and the build succeeds with no task.

The [`.kizz.json`](@/reference/kizz-json.md#never-a-dependency) of the current directory is never a dependency of any step or task:
every access to it is left out of the step's record and counted with the step's ignored accesses,
a command's write of it makes no last writer and no edge of the learned order, a task program's write of it fails the task,
because kizz owns it, and the listing of the current directory, recorded and compared, leaves out its entry.
So its appearing, changing or disappearing never makes a task run again.
The rule is not configurable: no option, no `kizz.md` setting and no ignore pattern turns it on or off.
A `.kizz.json` in any other directory, a subdirectory of the current directory included, is an ordinary file.

### The clone and the merge

Builds and runs on one cache do not wait for each other while their tasks run:
each holds the cache lock only to make its clone and to merge it back.
Two builds in one worktree at the same time are still not safe, because their commands overwrite each other's files.

* The merge takes, for each entry that the build wrote or deleted, the newer of the build's value and the cache's,
  so the result that ran or was restored last wins, and a step record wins or loses whole.
  An entry under a path that `kizz cache reset` reset after the clone was made is dropped.
  A wrong pick costs only a rerun: a step record is used only when every recorded input matches the disk.
* After the merge, the build's results are what `kizz why` shows and what later builds and runs start from.
* A build or run that ends without merging, because it was killed or crashed, leaves its clone, and the next build or run merges it,
  then deletes it.
* When the merge fails, `this run's results were not merged into the cache yet:` with the reason goes to standard error,
  and the clone stays for the next build or run to merge; after three failed attempts it is dropped with a notice.
  The results of a clone of a cache that was since wiped by `kizz cache reset --all`,
  or that changed its schema version or identity, are dropped, with a notice.
  The exit status stays the build's own.
* Recovered results that could not be merged or deleted get a notice on standard error, which names the clone's directory;
  those merged and deleted get none.
* With [`KIZZ_CACHE_TIMINGS=1`](@/reference/environment.md#kizz-cache-timings), the clone and the merge print how long they took.

### `TAG`

One or more build tags separated by spaces, such as `kizz build fix ci`.
Tag names use ASCII letters, digits, `_`, and `-`, and match case-insensitively.
Passing `--help` after one or more tags
(`kizz build ci --help`) renders any `## Tag: <name>` Markdown documentation alongside the matching tasks.
Without any tag, `kizz build` exits with status 2 and lists the available tags.

### `--explain`

Prints the full reasons for every command, the cached ones included, under the step line of each command,
and a line at the start of each pass after the first that says what the pass before did: a command ran,
a task program changed a file, or both.
Each cached command is listed once, the first time the build reaches it,
under the `unchanged` line of its task when the task did not run.
It also prints every fetch of a task program, remote modules included, as `fetched`, its kind, its URL and its task,
with how kizz decided it under it, the unchanged ones included, as `kizz why` shows it.
By default, kizz prints the lines of the tasks that ran, with a status for each, and only counts the fully cached tasks,
and no line narrates the passes.
[Caching](@/guide/caching.md) lists every reason,
and [Seeing what was fetched](@/guide/fetching.md#seeing-what-was-fetched) every decision of a fetch.

### `--cache-unknown-syscalls`

Caches the results of commands that made a system call that the tracer does not know.
By default such a result is not cached, so the command runs again on the next build.
Either way, kizz warns about each such command, naming each unknown call by its number:
the line `system calls the tracer does not know (cached only with --cache-unknown-syscalls)` among the [warnings](#warnings) of the
build counts them.
The option is not part of a step's key, so a result cached with it is reused by later builds with or without it.

### `--fail-unchecked`

Fails a task whose program leaves a non-zero exit or a signal unchecked: the command's `run()` has no `expect`,
and the program never read the result's `rc` or `signal` and never encoded the result.
The task fails when its program ends, and its failure block lists each unchecked command, how it ended and its captured output.
By default, such an exit does not fail the task, and kizz warns about it once the build settles,
for each unchecked exit in the results that stand:
the line `unchecked non-zero exits (--fail-unchecked fails them)` among the [warnings](#warnings) of the build counts them.
The option is off by default; [the kizz.md page](@/guide/kizz-md.md) explains how a program checks a result.

### `--offline`

Stops kizz's own fetches, of remote modules and of `fetch()`, from asking upstream: no source is checked, `ttl` is ignored,
and what the fetch store of the cache holds is used.
It neither blocks nor allows the network access of commands,
which their [`network`](@/reference/starlark.md#network) argument governs as in any build.

* A source in the store is used with no request, so a build works offline only with content that this machine fetched before.
* A `fetch()` of a source that the store does not hold uses an existing destination file or mirror directory read-only,
  and records nothing in the cache; a missing destination fails the task.
  With `sha256=`, an existing file is checked against the hash: a match is used with no warning, and a mismatch fails the task,
  naming both hashes.
  Otherwise the destination is used as it is, unverified, with a warning that it cannot be verified.
* A vendored mirror is verified against its `.kizz.vendor`, and only the files that do not match are warned about.
* A remote module that the store does not hold fails the task with a message that names its URL.
* The next build without `--offline` checks sources by the usual rules: a source still fresh by `ttl`,
  or an immutable source in the store, is not checked, and mirrors are written by the mirror table as usual.

The option is off by default, and it is not part of a step's key.
[Working offline](@/guide/fetching.md#working-offline) shows how to use it.

### `--dns-server`

`--dns-server=<spec>` adds DNS servers to the system resolver for kizz's own name lookups:
the host names of the [`network`](@/reference/starlark.md#names-in-rules) rules of the steps that run.
It is repeatable, and each value is a comma list, such as `--dns-server=doh:1.1.1.1,dot:9.9.9.9,8.8.8.8`.
A spec is `[udp:|tcp:|dot:|doh:]IP[:port][#tls-name]`:

* No prefix is plain DNS on port 53, over UDP, and over TCP when an answer is truncated; `udp:` and `tcp:` use only that one.
* `dot:` is DNS over TLS, on port 853 by default.
* `doh:` is DNS over HTTPS at `/dns-query`, on port 443 by default.
* An IPv6 address with a port is written in brackets, `[2001:db8::1]:53`.
* TLS verifies the server's certificate against its IP address, unless `#tls-name` names the host to verify instead,
  such as `dot:9.9.9.9#dns.quad9.net`; a `#name` needs `dot:` or `doh:`.

Repeated `--dns-server` options and [`KIZZ_DNS_SERVERS`](@/reference/environment.md#kizz-dns-servers) combine into a deduplicated
union alongside the system resolver (`/etc/resolv.conf` and `/etc/hosts`); neither replaces the other.
An invalid spec in either source (such as `9.9.9.9.9`) exits with status 2 before anything runs, even if the other source is valid.
These servers are used for kizz's own lookups and are never added to a command's allow-list,
though commands under `network = True` or `kizz execute` may forward port-53 queries to them without a separate rule
(see [DNS lookups](@/reference/starlark.md#dns-lookups)).
If no resolver can resolve a hostname in a rule, that step fails (see [failures](#failures)).
Resolvers start lazily on the first hostname lookup, so builds with no lookups spawn no resolver threads.
Not part of step keys, so changing DNS servers never invalidates cached steps.

### `--json`

Writes the build's records to standard output in place of the text: JSON Lines, one JSON object on each line,
the `build` record first and the `summary` record last, with a `task` record for every selected task,
a `step` record for every step, and the held failures and warnings.
[The kizz build records](@/reference/build-report.md) lists every record and field.
Nothing else is written to standard output: no banner, no live status line and no color, with `--color always` too.
Standard error keeps kizz's own errors and the lines of `print(..., debug=True)`.
Unlike `kizz run --json`, it needs no `--output`.

### `--output`

`--output=<file>` writes the same records as `--json` to `<file>`, in an existing directory, when the build ends,
whether it succeeded, failed, did not settle or was interrupted: into `<file>` in place when it exists,
or through a new hidden file renamed to `<file>` when it does not, as `--output` of [`kizz execute`](#kizz-execute) says.
Standard output keeps the text; with `--json` too, both hold the records.
An `--output` that names a directory, or a file in a directory that does not exist, is a usage error with status 2,
checked before the cache lock is taken, so nothing waits and nothing runs.
A file that cannot be written is an error: a build that otherwise succeeded then exits with 2, and any other status stays.
[The kizz build records](@/reference/build-report.md) lists every record and field.

### `--no-preload`

Does not read [`.kizz.json`](@/reference/kizz-json.md) for the order of the tasks, and reports nothing about it,
not even when it is invalid.
A build with an empty cache then takes the passes of the order in which the tasks are discovered.
A build that succeeds still saves the file, unless `--no-save-preload` is given too:
the order of each task comes from the cache alone,
and kizz reads the file then only to compare and to keep the sections it does not know; an invalid file is replaced silently.
The option is off by default, and it is not part of a step's key, a program hash or a record.

### `--no-save-preload`

Never writes [`.kizz.json`](@/reference/kizz-json.md): a build that succeeds neither creates nor replaces it.
The file is still read for the order of the tasks, and its warnings are still reported.
It is recommended in CI, so that a build never changes the checkout.
With `--no-preload` too, the file is not opened at all.
The option is off by default, and it is not part of a step's key, a program hash or a record.

### `--max-passes`

`--max-passes=N` stops a build that has not settled once pass N still did work, the pass that confirms nothing changed included,
so with `--max-passes=1` a build succeeds only if it runs nothing.
N is a whole number of at least 1; `0`, a negative number or anything else is a usage error with status 2, and nothing runs.
Without it, the limit is 10 when every selected task is known,
by a task record in the cache or by an edge of [`.kizz.json`](@/reference/kizz-json.md) that names it, and otherwise,
on a learning run, the larger of 10 and one more than the number of selected tasks.
The option replaces either default, smaller or larger.
A build can also stop earlier, when two passes in a row leave the same tasks unsettled: [Failures](#failures) gives both rules.
It is not part of a step's key, a program hash or a record, and `kizz run` has no such option.

### `--sequential`

Runs one task at a time.
It is the default, so giving it changes nothing.
`--sequential` and `--parallel` exclude each other: giving both is a command-line error.

### `--parallel`

Planned: `--parallel` will run independent tasks at the same time.
Today the parser accepts it, but `kizz build --parallel` prints `error: parallel execution is not implemented yet` and the rest of
that message, runs nothing, and exits with 2.
[Planned features](@/guide/planned.md) describes it.

### `-h`, `--help`

Prints the help of `kizz build` and exits with 0.

### Output

Standard output holds the progress lines, the failure blocks, the warnings and the final line;
[Output of a build](#output-of-a-build), [Failures](#failures) and [Warnings](#warnings) below explain them.
With `--json`, standard output holds the build's records in their place, and `--output` writes the same records to a file;
[the kizz build records](@/reference/build-report.md) describes them.

* For each run of a task that ran, when that run ends, the task line,
  then one step line for each fetch that changed files and each command that ran.
  A task ran in a pass when a command of it ran, a fetch of it changed files, its program changed a file,
  or it failed in a way not already shown in an earlier pass.
* `ok: N tasks unchanged  T`, after the last progress line, which counts the fully cached tasks,
  the tasks that never ran in the build, with the time kizz spent on them; it is left out when there are none.
  With `--verbose`, each fully cached task has its own line, with status `unchanged`, in place of the count,
  and each cached step of a task that ran has its step line, with status `cached`.
* No line for a `run()` that fails before kizz records its step or asks the tracer to run it: a bare program name without `PATH`,
  an invalid `ignore` or `track` pattern, a `~/` pattern without `HOME`, a failure of kizz's own state,
  such as a cache that it cannot read, or a step again after a tracer failure in an earlier pass, which showed it then;
  its task's line shows the failure, with `FAIL`.
* A program that is not found or not executable, a command that cannot start, such as one whose `cwd` does not exist,
  and a tracer failure get their step line, with `FAIL`.
* No command output while the build runs: a build never streams, whatever `stream` says,
  and with `--verbose` it shows a step's captured output only once the step ended.
* On a terminal only, one live status line, `running <task>: <command>`, cut to the terminal's width,
  drawn when a step starts and erased before any other line is printed, on either stream.
  It shows with `--color never` and `NO_COLOR` too, since it needs a terminal and not color.
  Output that is not a terminal, such as a pipe or a file, holds no carriage return and, without color, no escape sequence.
* No `print()` line: those of a task are held with its run,
  and shown with [`--verbose`](@/reference/command-line.md#v-verbose) and in the block of a failing task.
  A [`print(..., debug=True)`](@/reference/starlark.md#debug) line goes to standard error at once instead,
  as `<task>  <file>:<line>  pass N: <text>`, in every pass.
* Nothing about a failure while the build runs, beyond `FAIL` on its task and step lines.
* Nothing about a warning while the build runs.
* After the `ok:` line, on standard output, one block for each task failing when the build ends,
  in the order in which the tasks failed in the last pass; [Failures](#failures) below describes it.
  A task that failed in an earlier pass and succeeds when the build ends has no block.
* When the build did not settle, on standard output where the blocks are, why it did not.
* After the blocks and before the final line, on standard output, the warnings: those that belong to no task whole,
  then one line for each kind of warning that occurred; [Warnings](#warnings) below describes them.
* The final line, always the last line of standard output: `build succeeded`, `build failed`,
  `build did not settle` or `build interrupted`, then `: T tasks, F failed, R ran, C cached`,
  `; intermediate failures: N` when tasks failed in an earlier pass and succeed when the build ends,
  and the time of the whole build.
  The counts are of tasks: T the selected tasks, F those failing when the build ends, R those that ran in any pass,
  and C the fully cached ones.

#### Output of a build

A task line reads `task  file:line  [pass N]  status  OK|FAIL  this-time[ / last-time]`, and a step line, indented by two spaces,
`step N  command  status  OK|FAIL  time`.
A fetch that changed files reads ``fetch  <kind> `<URL>`  changed N files (W written, R removed)  OK|FAIL  time``,
with the URL in backticks, as in every line that names a fetch.

* When standard output is not a terminal, fields are separated by exactly two spaces, with no padding.
  On a terminal, the time field of a task line, a step line,
  the `ok:` line and the final line is right-aligned to the terminal's width;
  a line too long for the width keeps two spaces before its time.
* `task` is the task's `name=`, else its heading, else its `file:line`;
  `file:line` is the path of its `kizz.md` relative to the current directory and the line of its opening fence.
* `pass N` follows `file:line` only for a run in pass 2 or later.
* A step's command is its arguments joined with spaces, on one line, with control characters escaped,
  and cut in its middle to 72 characters when longer: its first 36 characters, `…`, and its last 35,
  so that the program and the last arguments stay visible.
  Lengths are counted in characters, and a cut never splits a character.
* A status is printed once.
  When a task has exactly one step line and that step's status is the task's, the step line has no status:
  `step N  command  OK|FAIL  time`.
  With two or more step lines, a fetch line, or a step status that differs from the task's, every step line keeps its status.
* `OK` or `FAIL` says whether the task's run, or the step, failed.
* A step's time is how long its command ran; a task's time is the sum of the times of its steps that ran, fetches included.
  `/ last` follows with the time of the previous run when the two differ by more than 20% and by more than 1 s.
  Times read `0.4s`, `41.2s`, `1m12s` or `1h02m`, and a step time under 0.1 s is left out.

The status of a line comes from one fixed vocabulary.
It is the short status kind alone, or the kind with one count, and never a path, a name or a reason phrase:

| Status | When |
| --- | --- |
| `new` | The step has no record: it never ran. |
| `changed (<counts>)` | Inputs changed: for each summary access kind with at least one changed path, in strength order, the count and the kind, such as `changed (2 read, 1 probe)` or `changed (1 missing)`. |
| `program changed` | The task program changed. |
| `args changed` | The arguments changed. |
| `env changed (N variables)` | The environment changed: N variables were added, removed or changed. |
| `options changed (N options)` | N run options changed, among `cwd`, `stdin`, `capture`, `ignore`, `track`, `timestamps`, `machine` and `untraced`. |
| `machine changed (N names)` | The machine state that the step names changed: N values. |
| `always` | The command is marked `always`, its task `cache=never`, or `kizz run --quiet --no-cache` was given. |
| `untraced` | The command runs untraced. |
| `uncacheable`, `uncacheable (N files)`, `uncacheable (N system calls)` | The previous run could not be cached; the count is of the files that something other than the command changed while it ran, after the command read them, or of the system calls that the tracer does not know. |
| `failed before` | The task fails again from the cache without running a command. |
| `denied` | The tracer denied a network call of the command, which its `network` argument does not allow: the build stopped, and the run stored no record. |
| `unchanged` (task), `cached` (step) | Nothing changed: the result comes from the cache. |

* The count is given whenever the reason has a list, in the singular for one, as in `changed (1 read)`.
  The counts of `changed` are by summary access kind, as [Access kinds of a changed input](#access-kinds-of-a-changed-input) says;
  a kind is never in a plural form, and a kind with no changed input is left out.
* A step with several reasons shows the first, in the order of this table.
* A task's status is the status of its first step that ran.
  A task that ran no command shows `program changed` when its program changed a file, or when it failed outside a command,
  such as with `fail()` or a `run()` that failed before its command started; `failed before` when it failed again from the cache;
  and `changed (N files)`, with the files that its fetch changed, when only a fetch changed files:
  that count is of files a fetch wrote, not of changed inputs.
* The detail of a status is printed only with [`--verbose`](@/reference/command-line.md#v-verbose),
  [`--explain`](@/reference/command-line.md#explain) and [`kizz why`](#kizz-why).
* With color ([`--color`](@/reference/command-line.md#color)), a status has the color of its kind, its count included:
  `new` and the `… changed` kinds cyan, `always` and `untraced` magenta, `uncacheable` and `failed before` yellow,
  `unchanged` and `cached` dim.

A task during whose one step something else changed 2 files that the command had read, so that its previous run could not be cached,
prints by default:

```text
build-release  kizz.md:12  uncacheable (2 files)  OK  41.2s
  step 1  cargo build --release  OK  41.2s
```

With `--verbose`, after its `started` line, its step line and its output, the task line and the detail under it:

```text
build-release  kizz.md:12  uncacheable (2 files)  OK  41.2s
  ran because:
    the previous run could not be cached: 2 files changed after the command read them:
      `src/lib.rs`: changed by something else while the command ran
      `src/main.rs`: changed by something else while the command ran
```

A file that the command itself read and then rewrote does not make its result uncacheable:
[Access kinds of a changed input](#access-kinds-of-a-changed-input) shows how such a file is explained.

#### Details

The detail of a status, which `--verbose`, `--explain` and `kizz why` print, has one form: the reason on its own line,
ended with `:` when a list follows, then each entry of the list on its own line, indented by two spaces more: the path in backticks,
or the name, then a colon, a space and its note when it has one, such as `changed by something else while the command ran`.
An entry of changed inputs begins with its access kinds, before its path, as the next section says.
A list is never joined with commas on one line: changed inputs, files changed after the command read them,
system calls that the tracer does not know, environment variables, machine values, options and patterns, and, in `kizz why`,
untracked `/proc` and `/sys` accesses and connections each have one line per entry.
Under `--verbose` a list longer than 20 shows its first 20 and then `… and N more`; `--explain` and `kizz why` show every entry.

#### Access kinds of a changed input

Every changed input in `kizz why`, `--explain` and the `--verbose` detail begins with how the command used the path,
its access kinds, then the path in backticks, `:` and the change, then `; last written by` and who last wrote it:

```text
ran because:
  2 inputs changed:
    read   `src/lib.rs`: content changed (hash differs); last written by something outside kizz
    probe  `/run/.containerenv`: metadata only, not read, so not hashed: inode 1234 → 5678, modified 1764756131.000000000 → 1764756463.000000000; last written by something outside kizz
```

* The kinds are `read`, `exec`, `list`, `xattr`, `probe`, `missing`, `write` and `unknown`, in that order of strength.
  A path used several ways lists every kind in that order, joined with `+`, such as `read+probe`; the first is its summary kind,
  which the status counts and the records name as `kind`.
* `missing` is the one kind of a path that the command looked for and did not find, and that appeared since.
* `write` is listed only for an input that the command also wrote, a self-inflicted one, or that it only wrote.
* `unknown` is the one kind of an input whose record holds none; it never fails an explanation.
* The kinds are padded with spaces to the width of the longest kinds of the list, then two spaces precede the path.

The change reads:

* `content changed (hash differs)`, or `the program changed (hash differs)` when the summary kind is `exec`;
* for a file that was not read, `metadata only, not read, so not hashed:` and each field that differs as `name old → new`,
  joined with `, `: `size`, `modified`, `changed`, `inode`, `device`, `mode`, the permission bits in four octal digits, and `owner`,
  as `uid:gid`, in that order; a time is seconds since the Unix epoch with nine decimals;
* for any other change of an input whose summary kind is `probe`, `not read, so not hashed:` and the change;
* `looked for and not found, now appeared`;
* ``entries changed: + `name`, - `name`, ~ `name` `` for entries that appeared, disappeared or changed type,
  at most 10 of each and then `and N more`, `entries changed` alone when the names were not kept, or `order of entries changed`;
* `extended attributes changed:` and the names in the same form, or alone when no name is known;
* `type file → directory`, or `type changed` when kizz cannot name both;
* otherwise, as before: `disappeared`, or what changed about the size, permissions, owner, timestamps or link target,
  such as `size changed from 14 to 19 bytes`, for a file that was read and whose size changed.

The one-line reason of `kizz run` names the first changed input as `` <kinds> `path`: <change> ``,
such as `` read `src/lib.rs`: content changed (hash differs) ``, and counts the rest, as `, and 2 more inputs changed`.

A command that reads or runs a file and then rewrites it in the same run is cached;
kizz compares the file's content before the command's first write of it with its content after the run.
The step's detail lists such files under `rewrote N of its own inputs:`, one entry for each:

```text
rewrote 2 of its own inputs:
  read+write  `mise.toml`: rewritten by this command, content changed; runs again next pass
  read+write  `mise.lock`: rewritten by this command with the same content
```

A changed one makes the step run once more when a pass next reaches it,
with the status `changed (1 read)` and the entry
`` read+write  `mise.toml`: rewritten by this command, content changed; last written by this command on its previous run ``.
A file that something else changed between the command's read and its write is a race, and keeps the uncacheable reason above,
`changed by something else while the command ran`.

#### Access kinds and excluding a path

Kizz reports how the command used each changed path, and never decides whether excluding it,
with an [`ignore`](@/reference/starlark.md#ignore) pattern, is safe: only the user knows what the command does with it.
The `.kizz.json` of the directory where kizz runs is the one exception, left out by kizz itself and not by a pattern,
as [`kizz build`](#kizz-build) says.
This table is a guide to that decision:

| Kind | What the command did with the path | What a change can mean for its result | What an ignore pattern gives up |
| --- | --- | --- | --- |
| `read` | Read its content. | The content reached the command, so its result can differ. | Rerunning when the content changes: the result can be stale. |
| `exec` | Ran it as a program, or the kernel loaded it to run one. | Another program ran, so its result can differ. | Rerunning when the program changes, such as after an update of a tool. |
| `list` | Read the directory's entries. | The command saw which entries exist, and can act on them, such as a glob or a search. | Rerunning when files are added to or removed from the directory. |
| `xattr` | Read or listed its extended attributes. | The command saw the attributes, and can act on them. | Rerunning when an attribute changes. |
| `probe` | Checked only that it exists, or its metadata, and never read it. | Often nothing; a change matters only if the command acts on the metadata, such as a size or a time. | Rerunning when the metadata changes; a change of content of a path that was only probed shows here as metadata. |
| `missing` | Looked for it and did not find it. | Now that it exists, the command can find it and behave differently, such as reading a configuration file. | Rerunning when the path appears, so the command never sees the new file. |
| `write` | Wrote it; listed for an input that it also read, probed or ran, a self-inflicted one, or alone for a path that it only wrote. | The build itself changes the path, the case of a self-inflicted rerun. | Rerunning after the command's own write, which is often the point of the pattern. |
| `unknown` | Kizz cannot tell: the record holds no kind. | Anything that another kind can mean. | Whatever the command did with it, which kizz cannot tell. |

#### Failures

Failures are held, never printed while the build runs, and printed once when it ends.
Each task failing then has one block:

```text
━━ FAIL lint  kizz.md:180  pass 2  step 2 ━━
command: cargo clippy --all-targets
cwd: .
exit: 101 (expect accepts 0)
looked for and did not find:
  `target/x`
  `Cargo.toml.orig`
print: lint: starting
output:
  … last 40 of 212 lines; full output: kizz why kizz.md:180
  <the last 40 lines>
error: run(): command `cargo clippy --all-targets`: exit code 101, which `expect` does not accept
  <where the error is, and the Starlark stack>
```

* The header names the task, its `file:line`, the pass from pass 2 on, and the failing step.
* `command:` is the command, whole, `cwd:` its working directory, and `exit:` its exit code with the codes that `expect` accepts.
  A command killed by a signal shows `signal: SIGKILL`, with the signal's name, in place of `exit:`.
* `looked for and did not find:` lists the paths that the task looked for and did not find, any of which may be the cause, up to 5,
  each in backticks on its own line, indented by two spaces; above 5 it is the one line `looked for and did not find: N paths`,
  and it is left out when there are none.
* A `print:` line for each line that the task program printed in its latest run.
* The command's output, under `output:`, or under `stdout:` and `stderr:` with `capture = "split"`, the default;
  an empty stream reads `none`.
  A stream of more than 40 lines shows its last 40, under `… last 40 of N lines; full output: kizz why <file:line>`,
  which ends with `the full output was not stored` when no stored record holds it.
* `error:` and the Starlark error, then, indented, where it is and the Starlark stack.
* A failure with no command, such as a bare program name without `PATH`, an invalid pattern, `fail()` or a script error,
  has no `command:`, `cwd:`, `exit:` or output lines.
  A program that is not found or not executable has the `command:` line only.
* With `--fail-unchecked`, the block lists each unchecked command with its `command:`, `cwd:`,
  its exit marked `(unchecked)` and its own output, then the `error:` that names the option.

A DNS lookup is not denied for being a lookup: kizz answers it, `REFUSED` under `network = False`,
as [DNS lookups](@/reference/starlark.md#dns-lookups) describes;
only the fail-closed checks and the limits of the checks can deny a call to port 53.
A command whose network call kizz denied,
under [`network = False`](@/reference/starlark.md#network) or outside the rules of its `network` list,
has the status `denied` on its step and task lines, and its block ends with the denial, the step's network rules,
and where the `run()` call is:

```text
━━ FAIL download  kizz.md:3  step 1 ━━
command: curl http://127.0.0.1:9/
error: run(): network call denied: connect to TCP 127.0.0.1:9 by /usr/bin/curl (process 845362): not allowed
  the step's network rules: network=False
   --> kizz.md:5:1
  <the Starlark stack>
error: the build stopped at a denied network call: it started nothing new, and the denied run was not recorded
build failed: 2 tasks, 1 failed, 1 ran, 1 cached  0.0s
```

* The denial names the call, `connect` or a send, the socket's protocol, `TCP` or `UDP`, when kizz learned it, the address and port,
  and the program with its process ID.
  When names that the command looked up answered the address, they follow it in parentheses,
  such as `connect to TCP 140.82.112.3:22 (github.com)`.
  A denial where kizz failed closed reads `an unknown destination` and may name no program; it gives its reason,
  `non-native call (…)`, `destination not read (…)`, `unspecified address family` or `socket not inspected (…)`,
  where an ordinary denial gives `not allowed`, as [the reasons](@/reference/execute-report.md#denials) describe.
  A call to port 53 whose redirected destination another thread changed during the call gives
  `redirected destination changed during the call`.
  A `connect` whose socket reached another peer than the allowed destination names both,
  as `connect to TCP 192.0.2.1:443 (reached 192.0.2.9:443)`, with the reason `peer not the allowed destination`.
  Kizz killed the command's process tree, so the block has no `exit:` and no output.
* A denial stops the whole build at once, unlike any other failure: the steps still running are cancelled,
  no further step or pass starts, and the denied run stores no record, so the next build runs the step again.
* The line `the build stopped at a denied network call: it started nothing new, and the denied run was not recorded` goes to
  standard error, in place of the message of an interrupt; with `--json`, the `step` and `task` records have the status `denied`,
  and the `failure` record's message is the denial.
* The step's network rules are written in full, each `PROTO:HOST:PORT`,
  such as `the step's network rules: network=["TCP:example.com:443", "ANY:[2001:db8::1]:443"]`, or as `network=False`.
  They are the rules in their full form, not the addresses that their names resolved to.

A step whose `network` list names a host that no resolver gave an address for fails before its command starts,
as an ordinary failure, not a denial, so the build goes on with the other tasks: its error says that the command did not start,
names each such host with what each resolver answered, and lists the resolvers asked,
the system resolver and those of [`--dns-server`](@/reference/command-line.md#dns-server).

A build that does not settle stops by one of two rules, and its first line says which.
The tasks that a pass leaves unsettled are the tasks that do work in the next pass.
The early stop: when pass K, for K of at least 3, did work in exactly the tasks that worked in pass K-1,
kizz stops with `the build did not settle: pass K left the same tasks unsettled as pass K-1`.
The limit: when pass N, the last that [`--max-passes`](@/reference/command-line.md#max-passes) allows, still did work,
kizz stops with `the build did not settle: it reached the limit of N passes (--max-passes), and pass N` and what
that pass still did.
When both apply at the same pass, the early stop is the one reported.
Under either line, kizz names the inputs that kept changing and who wrote them, the files that task programs kept changing,
or else the tasks that kept running commands, on standard output, where the blocks are.

#### Warnings

Warnings are held too, never printed while the build runs.
When it ends, after the failure blocks and before the final line, on standard output,
each warning that belongs to no task is printed whole, `warning: <message>`: the discovery warnings,
such as the one for a block with neither a target nor a name, a target expression that selects no task,
and those about [`.kizz.json`](@/reference/kizz-json.md#reading): a file or section that is ignored, or a file that was not saved.
Then each kind of warning that occurred has one line, in this order:

```text
warning: <N> <kind text>; first: <file:line>; details: kizz why <file:line>
```

| Kind text | Warnings of the kind |
| --- | --- |
| `unchecked non-zero exit(s) (--fail-unchecked fails it/them)` | Each unchecked exit in the results that stand once the build settles: the task, the command, how it ended, and whether the result came from the cache. |
| `step(s) with DNS lookups refused` | Each `network = False` command whose DNS queries kizz answered with `REFUSED` (without stopping the build): lists the command, distinct hostname count, cache status, each refused name (with query count when > 1), and any overflow count past 1024 names. Unlisted names refused under an allow-list do not emit a build warning; inspect them with `kizz why`. |
| `self-inflicted rerun(s)` | Each step that ran again in consecutive builds for a reason that it causes itself: the step, its command and the reason, ended with `:`, then each input on its own line, indented by two spaces. |
| `command(s) traced incompletely` | Each command traced incompletely, with the reason; its result is not cached. |
| `file(s) changed by something else during a run` | Each command during whose run something else changed a file after the command read it; its result is not cached. The reason, with the count of files, ends with `:`, then each file is on its own line, indented by two spaces. |
| `system call(s) the tracer does not know (cached only with --cache-unknown-syscalls)` | Each command that made system calls that the tracer does not know, with their numbers, and whether its result was cached. |
| `fetch warning(s)` | Each stored copy that the `"warn"` failure policy used, and the other notices of fetches and remote modules: a destination used unverified offline, a mirror file overwritten after a local edit, a vendored file that does not match, and a fragment option that took its built-in default. |
| `remote module(s) that changed` | Each remote module whose content changed since the previous build, with its URL and revisions. |

* `N` counts the warnings of the kind, each once per step and build, and the kind text is singular when N is 1.
* `first:` is the `kizz.md` and line of the first task that warned of the kind, and `kizz why <file:line>` shows that task.
* With `--verbose`, every warning of the kind follows its line whole, each of its lines indented by two spaces.
* No warning is repeated after the build.

For example, two tasks that leave a non-zero exit unchecked:

```text
warning: 2 unchecked non-zero exits (--fail-unchecked fails them); first: kizz.md:3; details: kizz why kizz.md:3
build succeeded: 2 tasks, 0 failed, 2 ran, 0 cached  0.1s
```

On Ctrl-C, kizz starts nothing new, and the running command receives the interrupt once.
A command of a build starts with the default action for `SIGINT`, even when kizz inherited it ignored,
for example as a background job of a shell without job control, so the interrupt reaches it.
For a traced command, kizz kills whatever still runs 2 seconds later, and the command's result is not cached.
For an untraced step, the interrupt and kill target its original process group and the direct child;
descendants that escaped the group cannot be found or killed by kizz.
Output draining stops on cancellation, so inherited pipes cannot prevent exit.
Kizz then closes its clone, merges it into the cache as step 7 [above](#kizz-build) says, releases and deletes the lock file,
and exits with 130.

### Exit statuses

* 0 when the build succeeds, which a target that selects no task also gives.
* 1 when a task fails in the pass that ends the build, when kizz denied a network call of a command,
  or when the build does not settle.
* 2 without a target, for an invalid target expression, for an invalid `--output`, for a configuration error, for `--parallel`,
  and for a cache that cannot be located, locked, opened or used, such as one that belongs to another machine or user.
  Kizz's own errors, such as a thread that it cannot start, also exit with 2.
  So does an overflow of kizz's stack, as in a task program that nests values too deeply, after kizz deletes the lock file.
  A records file that cannot be written makes a build that otherwise succeeded exit with 2.
* 130 when Ctrl-C interrupts the build.

### Examples

A first build runs the command of the task tagged `ci`, whose program then writes `out/count.txt`,
and checks the task again in a second pass, which runs nothing and prints nothing:

```sh
kizz --no-banner build ci
```

```text
count  kizz.md:5  new  OK  0.1s
  step 1  wc -w notes.txt  OK  0.1s
build succeeded: 1 task, 0 failed, 1 ran, 0 cached  0.2s
```

The next build finds nothing changed and counts the fully cached task:

```sh
kizz --no-banner build ci
```

```text
ok: 1 task unchanged  0.0s
build succeeded: 1 task, 0 failed, 0 ran, 1 cached  0.0s
```

With `--verbose`, the fully cached task has its own line in place of the count:

```sh
kizz --no-banner --verbose build ci
```

```text
count  kizz.md:5  unchanged  OK  0.0s
build succeeded: 1 task, 0 failed, 0 ran, 1 cached  0.0s
```

After `notes.txt` changes to `one two three four`, `--explain` prints the full reason under the step, and narrates the second pass:

```sh
kizz --no-banner build --explain ci
```

```text
count  kizz.md:5  changed (1 read)  OK  0.1s
  step 1  wc -w notes.txt  OK  0.1s
    ran because:
      1 input changed:
        read  `notes.txt`: size changed from 14 to 19 bytes; last written by something outside kizz
pass 2: a command ran and a task program changed a file in pass 1, so every selected task is checked again
build succeeded: 1 task, 0 failed, 1 ran, 0 cached  0.2s
```

In another directory, a task whose command exits with a code that its `expect` does not accept fails the build, with status 1.
Its `kizz.md` has the heading "Check the config" on line 3, and on line 7, under `env.inherit("PATH")`,
the call `run("cat", "config.txt", expect = [0])`, while `config.txt` does not exist:

```text
Check the config  kizz.md:5  new  FAIL  0.0s
  step 1  cat config.txt  FAIL
━━ FAIL Check the config  kizz.md:5  step 1 ━━
command: cat config.txt
cwd: .
exit: 1 (expect accepts 0)
looked for and did not find:
  `/etc/ld.so.preload`
  `config.txt`
stdout: none
stderr:
  cat: config.txt: No such file or directory
error: run(): command `cat config.txt`: exit code 1, which `expect` does not accept
   --> kizz.md:7:1
    |
  7 | run("cat", "config.txt", expect = [0])
    | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
    |
  Traceback (most recent call last):
    * kizz.md:7, in <module>
        run("cat", "config.txt", expect = [0])
build failed: 1 task, 1 failed, 1 ran, 0 cached  0.1s
```

Without a target, and with `--parallel`, the build exits with 2:

```sh
kizz --no-banner build
```

```text
error: no target given; give one target, or several joined with `+`; the available targets are: ci
```

```sh
kizz --no-banner build --parallel ci
```

```text
error: parallel execution is not implemented yet; `kizz build` runs one task at a time with --sequential, the default
```

## `kizz why`

Prints the reasons that the most recent build recorded for each command of the tasks under a path, how each command ended,
its output, and what each of those tasks fetched.

```text
kizz why [--cached=<true|false>] [--inline-shell-reasons] [<path> | <kizz.md>:<line>]
```

It runs no task, and it reads the cache under the cache lock, so it waits only while another command holds that lock,
and says what it waits for.
It reads only what the cache holds: a build's or a run's results show once its [merge](#the-clone-and-the-merge) is done.

### `--cached`

`--cached=false` shows tasks with at least one command that ran.
`--cached=true` shows tasks with at least one command and every command served from cache.
Each matching task includes all its steps.
Omit the option to see every task, including tasks with no commands, such as a task that only fetches.
The option selects by commands only: a task's fetches are shown with it, and do not count as commands.
It filters a task selected by `<kizz.md>:<line>` the same way.

### `--inline-shell-reasons`

Lists, in place of the report, every step of the selected tasks whose `run()` gave an
[`inline_shell_reason`](@/reference/starlark.md#inline-shell-reason), so that the reasons can be reviewed.
It selects the tasks as the report does: those of the most recent build under the path, or the task that `TARGET` names,
and `--cached` still filters them.

* The first line counts the steps: `In the most recent build under`, the path, and the number of steps that gave a reason.
* Each step then has one line with its task, as `kizz.md:<line> (<heading>)`, the task's name, the step number and the command,
  followed by the indented line `reason:` with the reason, as the step record keeps it.
  The steps are sorted by `kizz.md` path, then by the line of their task, then by step number.
* When no step gave a reason, it prints `No step of the most recent build under`, the path, and `gave an inline shell reason.`,
  and exits with 0.

It lists only the tasks that a build or `kizz run` has run, because a reason is known only once its `run()` call ran.

```sh
kizz --no-banner why --inline-shell-reasons
```

```text
In the most recent build under `.`, 1 step gave an inline shell reason.

kizz.md:12 (Archive), task `archive`, step 1: `sh -c tar -c notes | gzip -n > tmp/notes.tar.gz`
  reason: tar and gzip are chained through a pipe to keep the archive reproducible
```

### `TARGET`

Selects which recorded tasks to explain:

* Omitted: all tasks from the most recent build under the current directory.
* `<name>`: the task named `<name>` in `./kizz.md` (or the unique match in a subdirectory), showing full stdout/stderr.
  If multiple subdirectories define `<name>`, kizz exits with status 2 and lists `<subdir1>/<name> <subdir2>/<name>`.
* `<subdir>/<name>`: the task named `<name>` in `<subdir>/kizz.md`, showing full stdout/stderr.
* An existing directory or `kizz.md` path: all recorded tasks under that path.
* `<kizz.md>:<line>`: the recorded task opening on `<line>`, showing full stdout/stderr.

### `-h`, `--help`

Prints the help of `kizz why` and exits with 0.

### Output

* `The most recent build ran`, the number of matching tasks under the path, and the path, with `:<line>` for a selected task.
* Each task with its targets, marked `(failed)` when it failed, or `no commands ran` when it ran none.
* For each step: its command, then, when its `run()` gave an [`inline_shell_reason`](@/reference/starlark.md#inline-shell-reason),
  the line `inline shell reason:` with the reason, then how it ended, `exit:` with its exit code,
  `signal:` with the signal that killed it, such as `signal: SIGKILL`, or `exit: none` with why it never started.
  The ending and the output come from the stored record, so a cached step shows those of the run that the cache replays.
* The step metadata, on one line after the ending: when the step was hit, `cached;`, the number of hits and, as `last restored at`,
  the time of the last hit; then how many times the step ran, when its last run ended and how long it took,
  and its cumulative and average run time, such as
  `cached; 37 hits, last restored at 1765707360.500000000; ran 4 times, last at 1765707300.000000000 taking 14.0s, 56.0s in total, 14.0s on average`.
  The average is the cumulative time divided by the runs; a step that was never hit has no hit text and no restore time.
  Times are seconds since the Unix epoch with nine decimals, and durations have the form of the build's lines.
* Why the step ran or was cached, its untracked `/proc` and `/sys` accesses, and its connections.
  IPv4 and IPv6 connections whose address was returned by a DNS lookup during the command are annotated with the matching hostname,
  such as `140.82.112.3:443 (github.com)`.
  A Unix socket path that kizz resolved to another path for a [`sockets`](@/reference/starlark.md#sockets) pattern list shows both,
  such as `Unix socket /tmp/link.sock (resolved to /run/s.sock)`.
* The Unix sockets that the step's [`sockets`](@/reference/starlark.md#sockets) policy refused,
  listed after its connections under `sockets refused:` when there are any, one line per socket in the form of the connections,
  sorted, each with the hint `add it to sockets = [...] if the command needs it`.
  For a socket that kizz resolved to another path, the hint names the resolved path, the one that a pattern must match,
  such as ``add `/run/s.sock` to sockets = [...] if the command needs it`` for a link resolved to `/run/s.sock`.
  The step record keeps them, so a cached step shows those of the run that the cache replays.
  Up to 1024 distinct sockets are recorded per command; the rest are counted on a trailing line
  (for example, `+3 more sockets refused past the first 1024`).
  Refused sockets are diagnostic only and never affect step keys or cache checks.
* Intercepted DNS queries for the step, listed after its connections and refused sockets: `names looked up: none`,
  or one line per hostname showing its returned addresses, `no address`, or `refused` with the reason
  (`unlisted`, `network=False`, or `not an allowed DNS server`),
  plus `(N lookups)` when queried more than once—for example, `example.com: refused, unlisted (3 lookups)`.
  Up to 1024 distinct names are recorded per command; any additional queries are summarized on a trailing line
  (for example, `+12 more lookups of names past the first 1024`).
  DNS lookups are diagnostic only and never affect step keys or cache checks.
* The system calls that the step made and that the tracer does not know, when there are any.
* The recorded machine state of each part that the step names, or of every part with `--verbose`.
* How many accesses the step's `ignore` patterns left out,
  together with its accesses to the `.kizz.json` of the directory where kizz ran,
  which are [never a dependency](@/reference/kizz-json.md#never-a-dependency).
* The step's stored output.
  For a task selected by `<kizz.md>:<line>`, or with `--verbose`, the whole output, each line indented under a heading:
  `stdout:` and `stderr:` for `capture="split"`, `output:` for `capture="merged"`,
  and the heading followed by `none` for an empty stream.
  Otherwise one line with the number of lines of each stream, such as `stdout: 1 line, stderr: 0 lines` or `output: 60 lines`.
  A command marked `interactive = True` had the terminal, so none of its output is stored:
  its step shows `output: none stored, the command was interactive and had the terminal` instead.
  Every command of a task marked `interactive=true` ran
  because `the task is interactive, so the command is untraced and runs every time`, and has no observed access.
* A step whose record is no longer in the cache says so in place of its command, and has no ending and no output.
* After the steps, each fetch of the task, remote modules included, in the order its program made them: its kind and canonical URL,
  how kizz decided (checked and changed, checked and unchanged, fresh by `ttl` with its age, reused from this build,
  read at the commit of the module that loads it, immutable, offline, or reused after a failed check with the error),
  the revision before and after, `stale` when the copy used was not verified, and for a file or a tree the numbers of files written,
  removed and adopted.
  A fetch reused under `on_failure="reuse"`, which printed nothing during the build, is shown with its error.
  No URL holds a password, and no header value is shown.
* A warning for each step that ran again in consecutive builds for a reason that it causes itself.

When no build recorded a task under the path, it prints `No build has recorded a task under` and the path.
When a build exists but the filter matches no tasks, it reports that separately.

### Exit statuses

* 0 when it printed the reasons, or that there are none.
* 2 for a `<kizz.md>:<line>` whose line is not a number, or on which no recorded task of the file opens.
* 2 for a cache that cannot be located, locked, opened or read.

### Examples

After the builds of [`kizz build`](#kizz-build):

```sh
kizz --no-banner why
```

```text
The most recent build ran 1 task under `.`.

kizz.md:5 (Count the words) [ci]
  step 1: `wc -w notes.txt`
    exit: 0
    ran 2 times, last at 1765707300.512000000 taking 0.0s, 0.0s in total, 0.0s on average
    ran because:
      1 input changed:
        read  `notes.txt`: size changed from 14 to 19 bytes; last written by something outside kizz
    untracked /proc and /sys accesses: none
    connections: none
    names looked up: none
    ignored accesses: 0
    stdout: 1 line, stderr: 0 lines
```

The task opens on line 5 of `kizz.md`, so `kizz.md:5` shows it alone, with its whole output:

```sh
kizz --no-banner why kizz.md:5
```

```text
The most recent build ran 1 task under `kizz.md:5`.

kizz.md:5 (Count the words) [ci]
  step 1: `wc -w notes.txt`
    exit: 0
    ran 2 times, last at 1765707300.512000000 taking 0.0s, 0.0s in total, 0.0s on average
    ran because:
      1 input changed:
        read  `notes.txt`: size changed from 14 to 19 bytes; last written by something outside kizz
    untracked /proc and /sys accesses: none
    connections: none
    names looked up: none
    ignored accesses: 0
    stdout:
      4 notes.txt
    stderr: none
```

```sh
kizz --no-banner why kizz.md:6
```

```text
error: no recorded task of `kizz.md` opens on line 6; its recorded tasks open on line 5
```

It exits with 2.

```sh
kizz --no-banner why sub
```

```text
No build has recorded a task under `sub`.
```

## `kizz list`

Lists runnable tasks and build tags discovered under the current directory,
with one-line summaries from their Markdown documentation.

```text
kizz list [--raw] [TAG...]
```

It reads `kizz.md` files without using the cache or taking the cache lock.

### `--raw`

Show the raw file, line number, matched heading, tags, and options for every discovered task instead of the grouped overview.

### `TAG`

Optional space-separated build tags to filter the listing (case-insensitive).

### `-h`, `--help`

Prints the help of `kizz list` and exits with 0.

### Output

By default, `kizz list` prints a grouped overview of runnable tasks
and build tags with one-line summaries from their Markdown documentation.
With `--raw`, it prints one line per discovered task in discovery order: its `kizz.md` path and line number, heading in parentheses,
tags in brackets, and options (`runnable`, `cache=never`, `interactive`), followed by a summary count.
Discovery warnings are written to standard error.

### Exit statuses

* 0 when the tasks are listed.
* 2 for a configuration error in any `kizz.md` or an I/O error reading the current directory.

### Examples

```sh
kizz list --raw
```

```text
kizz.md:5 (Count the words) [ci] count runnable
kizz.md:13 (Greet) [] greet runnable
2 tasks in 1 kizz.md file.
```

```sh
kizz list --raw ci
```

```text
kizz.md:5 (Count the words) [ci] count runnable
1 of 2 tasks selected by `ci`.
```

With an interactive task added at the end of `kizz.md`:

````markdown
## Shell

```starlark shell runnable interactive
env.inherit("PATH")
run("sh", interactive=True)
```
````

```sh
kizz list --raw
```

```text
kizz.md:5 (Count the words) [ci] count runnable
kizz.md:13 (Greet) [] greet runnable
kizz.md:21 (Shell) [] shell runnable interactive
3 tasks in 1 kizz.md file.
```

## `kizz cache`

The commands that look after the shared cache: [`kizz cache clean`](#kizz-cache-clean),
[`kizz cache reset`](#kizz-cache-reset) and [`kizz cache optimize`](#kizz-cache-optimize).

```text
kizz cache clean
kizz cache reset ...
kizz cache optimize
```

`kizz cache clean` and `kizz cache reset` wait until no build or run is live, and then take the cache lock,
so neither runs during a build; `kizz cache optimize` takes only the cache lock and runs while builds are live.
Each waits and says what it waits for.
`kizz cache clean` and `kizz cache reset` delete unread what crashed builds and runs left behind,
and say `deleted N orphaned clones of the cache without merging`; they end with a compaction of the database.
They change cache entries only, never project files, with one exception:
`kizz cache reset --remove-mirrors` deletes the files of the mirrors whose records it removes.
`kizz cache` without one of them is a command-line error, with status 2.
[Caching](@/guide/caching.md) explains what the cache holds.
None reads, writes or deletes [`.kizz.json`](@/reference/kizz-json.md).

### `-h`, `--help`

Prints the three commands and exits with 0.

## `kizz cache clean`

Removes the cache entries about files and dependencies that no longer exist, without asking.

```text
kizz cache clean
```

* It checks every recorded path.
* A step record that depends on a file that existed when it was recorded and no longer exists is removed as a whole.
* Task records, step positions and learned order of `kizz.md` files that no longer exist are removed too.
* So are the last-writer entries of paths that no longer exist.
  A write to a device, a character or block device such as `/dev/tty`, makes no last-writer entry, so there is none to remove.
* A step record that it keeps loses the tasks whose `kizz.md` no longer exists as owners.
* Dependencies on files that did not exist when they were recorded stay, because they are still valid.
* It also cleans the fetch store: it removes the fetched content that no source record references,
  the temporary files left in the store, and the destination records of mirrors whose directory no longer exists.
  It keeps source records and their content, which builds share by URL, and the cached git repositories with their refs;
  only `kizz cache reset --all` removes those.
  It never changes a file of the project.

It takes no option or argument besides help.

### `-h`, `--help`

Prints the help of `kizz cache clean` and exits with 0.

### Output

The number of recorded paths checked and of those that no longer exist, then what was removed, family by family,
or that nothing was removed.

### Exit statuses

* 0 when the clean finished, whether or not it removed anything.
* 2 for a cache that cannot be located, locked, opened or cleaned.

### Examples

```sh
kizz --no-banner cache clean
```

```text
checked 8 recorded paths; 0 no longer exist
nothing to remove: no cache entry is about a file that no longer exists
```

## `kizz cache reset`

Wipes every cache entry of the tasks under a path, or the whole cache with `--all`,
after it shows what it will remove and asks for confirmation.

```text
kizz cache reset [--yes] [--remove-mirrors | --keep-mirrors] [<path>]
kizz cache reset --all [--yes] [--remove-mirrors | --keep-mirrors]
```

* A path reset removes the step records, step positions, task records and learned order of the tasks under the path,
  the last-writer entries of paths under it, and the destination records of the mirrors at the path and under it.
  A write to a device, such as `/dev/tty` or `/dev/null`, makes no last-writer entry, so a reset has none of it to count or remove.
  A step record that tasks outside the path also own is kept, without the tasks under it.
  Source records and fetched content are kept, because builds share them by URL.
* `--all` wipes the whole cache, also one of another schema version or one that kizz refuses to use because of its identity.
* Each reset first prints what it will remove: the number of tasks, and of the entries of each family.
* It then asks `Remove these entries? [y/N]` on standard error and reads the answer from standard input.
  `y` or `yes`, in any case, goes ahead; any other answer removes nothing.
* Unless standard input and standard error are both terminals, a reset refuses to run without `--yes`.
* When there is nothing to remove, it says so and asks nothing.

A reset that removes the destination record of a mirror whose files are still in the project would leave those files untracked,
so it needs a choice:

* It lists each such mirror: its directory, its source, how many recorded files still hold the fetched content,
  how many changed since they were fetched, each of those on a line of its own after `changed since fetched:`,
  and how many directories that the fetch created would end up empty.
  A recorded path that is not a valid mirror path is listed after `rejected, never deleted:`.
* With `--remove-mirrors`, it deletes those files and directories; with `--keep-mirrors`, it leaves them in place, untracked.
* On a terminal without either option, it asks `Remove these entries and leave the mirrored files in place, untracked? [y/N]`
  instead; any answer but yes removes nothing.
* With `--yes`, or without a terminal, one of the two options is required,
  and without one the reset exits with status 2 and names both.
* A mirror whose files are all gone leaves nothing behind and needs no option,
  and an option given when no mirror is left changes nothing.
* Vendored directories and files fetched one at a time have no destination record, so a reset never touches them.
* A recorded file below a symbolic link, or below anything else that is not a real directory, counts as gone.

### `PATH`

The directory whose tasks' entries to wipe, relative to the current directory; the default is the current directory.
A path that no longer exists still matches the entries recorded under it.
A path with `--all` is an error, with status 2.

### `--all`

Wipes the whole cache instead of the entries under a path.
Before asking, it says if the cache has another schema version, belongs to another machine or user, or has no cache identity.
It is off by default.

### `--yes`

Skips the confirmation, so the reset goes ahead at once, also without a terminal.
It is off by default.

### `--remove-mirrors`

Also deletes the files of the mirrors whose destination records the reset removes: only the files that the record lists,
also one changed since it was fetched, and every directory that the fetch created and that ends up empty.
A file that no fetch wrote stays, and so does every directory that holds one.

* A recorded path must be a valid mirror path: valid UTF-8, relative, with no `.` or `..` component, no empty segment, and no NUL,
  newline or backslash.
  When the destination record of a mirror holds a path that is not, the reset is refused with status 2 before it asks,
  deletes anything or removes any entry, and the message names the mirror, its source and each such path.
* A path below a symbolic link, or below anything else that is not a real directory, is never deleted,
  and neither is a created directory that is no longer a real directory; this is checked again just before each deletion.
* The files are deleted before any entry is removed: when one cannot be deleted, the reset stops with status 2,
  names it and how many files and directories it deleted before it, and removes no entry,
  so the records still list the files that remain.
* With `--all`, it is refused, with status 2, for a cache of another schema version or identity, or without an identity,
  because its paths describe another machine; such a cache needs no mirror option.

It cannot be combined with `--keep-mirrors`, which is an error with status 2.
It is off by default.

### `--keep-mirrors`

Leaves the files of the mirrors whose destination records the reset removes in place, untracked.
The next build that fetches into such a mirror treats them as files with no record: those that hold upstream's content are adopted,
others are overwritten, and a file that upstream does not have stops the task.
It is off by default.

### `-h`, `--help`

Prints the help of `kizz cache reset` and exits with 0.

### Output

* First, `kizz cache reset wipes every entry for the tasks under` and the path, or with `--all`,
  `kizz cache reset --all wipes the whole cache at` and the cache directory, then the tasks and entries.
* With mirrors whose files are in the project, `the reset removes the destination record of` and the number of mirrors,
  then a line for each mirror and its changed files, then what `--remove-mirrors` or `--keep-mirrors` does with them.
* With `--remove-mirrors`, `deleted`, the number of mirrored files and directories it deleted, and the number of mirrors.
* Then `removed` and the entries of each family, destination records included, or with `--all`,
  `wiped the whole cache: removed` and the entries.
* When the answer is not yes, `reset declined; nothing was removed` instead.

### Exit statuses

* 0 when the reset finished, also when the answer declined it or there was nothing to remove.
* 2 for a path with `--all`, for a missing terminal without `--yes`, for an answer that cannot be read,
  for both mirror options together, for mirrors that would be left without a mirror option where none can be asked for,
  for `--remove-mirrors` on a cache that kizz cannot read as its own,
  for `--remove-mirrors` when a destination record holds a path that is not a valid mirror path,
  for a mirrored file or directory that cannot be deleted, and for a cache that cannot be located, locked, opened or changed.

### Examples

After the runs of [`kizz run`](#kizz-run),
`kizz cache reset --yes` printed a line
that begins `` kizz cache reset wipes every entry for the tasks under `/tmp/ref/demo`: 2 tasks; 3 step records, ``,
then the line below; the next reset found nothing to remove:

```text
removed 3 step records, 2 step positions, 2 task records, 0 learned-order entries, 1 last-writer entry
```

```text
the cache has no entries for tasks under `/tmp/ref/demo`; nothing to remove
```

Without a terminal and without `--yes`, a reset prints what it would remove, then refuses, with status 2:

```text
error: refusing to reset the cache without a terminal to ask for confirmation; pass --yes to reset without asking
```

## `kizz cache optimize`

Merges the results that crashed runs left and compacts the cache database.

```text
kizz cache optimize
```

* It takes the cache lock, and waits and says what it waits for while another process holds it,
  but it does not wait for live builds or runs: compacting the database is safe while they run.
* It first merges the results that crashed builds and runs left behind into the cache, and deletes what they left,
  as the next build would.
* When no build or run is live and no crashed one left results behind,
  it also removes the records that kizz keeps of deleted and reset entries for the merges of live builds; while any clone remains,
  they stay.
* It then compacts the whole database, which frees the space of deleted entries and reads faster.
  Builds compact on their own from time to time; this command does it at once.
* A cache without a database, or whose database holds no entry, has nothing to optimize.

It takes no option or argument besides help.

### `-h`, `--help`

Prints the help of `kizz cache optimize` and exits with 0.

### Output

`cache optimized:`, then the number of tables of the database before and after, its size on disk before and after,
and the time the compaction took.
A notice on standard error for each crashed run's results that could not be merged or deleted.
For a cache with nothing to optimize, `the cache at`, the cache directory, and `is empty; nothing to optimize`.

### Exit statuses

* 0 when the compaction finished, and when there was nothing to optimize.
* 2 for a cache that cannot be located, locked, opened or compacted,
  also one that kizz refuses because of its schema version or identity.

### Examples

```sh
kizz --no-banner cache optimize
```

```text
cache optimized: 4 tables → 1, 16.1 MB → 15.8 MB, 0.21s
```

## `kizz execute`

Runs one program, traces its whole process tree, and writes an observation report of every path that it touched.

```text
kizz execute --output=<file> [--compact] [--json] -- <program> [<arguments>...]
```

It needs no `kizz.md` and no cache: it never opens the cache, never takes its lock, and never creates a cache directory.
It never caches anything, so every run executes the program.
It records no dependencies, so its report shows every path that the program touched,
the [`.kizz.json`](@/reference/kizz-json.md#never-a-dependency) of the current directory included.
[Observing a command](@/guide/execute.md) explains what it is for and how to read its reports.

* The program and its arguments come after the required `--`, and the program runs without a shell.
* A program name with `/` names a file, relative to the current directory unless it is absolute.
  A name without `/` is looked up in kizz's own `PATH`, as `run()` looks one up in a task's.
  Each location that the lookup checks is an observation of the command's first program in the report.
  Without `PATH` in kizz's environment, a name without `/` is not found.
* The program gets kizz's whole environment, unchanged, and kizz's current directory.
* It checks no network call, and it allows and records every Unix socket but the sockets of `systemd-resolved` and `nscd`,
  which it always refuses softly, with no variable to change that, so that glibc's lookups go through intercepted DNS
  (see [soft refusals](@/reference/execute-report.md#soft-refusals)).
* It keeps kizz's standard input, output and error, its process group and its session, so it keeps the terminal.
  Kizz prints no banner, writes nothing to standard output, and writes to standard error only its own errors,
  such as a program that could not start, a tracer that failed, or a report that could not be written.
* Kizz waits for the whole process tree to end, then writes the report to `<file>`, as `--output` below says,
  so the program never sees the report.
* The report is written whatever happened: the program exited, was killed or could not start, or tracing failed.
  If kizz itself is killed, the traced processes die with it, and no report is written.

Signals, while the program runs:

* Kizz ignores `SIGINT` and `SIGQUIT`, as `time` does, and the program gets their default action, so Ctrl-C reaches it.
* Kizz forwards a `SIGTERM` or `SIGHUP` that it receives to the program; one sent to the whole process group arrives twice.
* Of these four signals, one that was ignored when kizz started stays ignored, for kizz and for the program.
* Ctrl-Z stops kizz with the program, and `fg` continues both.
  A traced process may still run after Ctrl-Z until its next traced system call or signal.

### `--output`

The file that the report is written to: `--output=<file>` or `--output <file>`.
It is required; there is no default.
A relative path is relative to the current directory.
Before the program starts, kizz checks that the path names a file, not a directory, and that the directory that holds it exists;
either failure is an error, with status 2, and nothing runs.
A `<file>` that exists, such as a regular file, a symlink, a FIFO or `/dev/stdout`, is opened, truncated and written in place,
following a symlink, and stays what it was: its inode, mode, owner and links.
This write is not atomic: a reader of the file can see it truncated or partly written,
and a hard link to the file sees the new content.
A `<file>` that does not exist is created through a new hidden file in its directory renamed to `<file>`.

### `--compact`

Writes a compact report, which combines the observations of every process into one set and lists no process.
By default the report is hierarchical: each process, with its programs and the paths that each program touched.

### `--json`

Writes the report as JSON instead of text.
By default the report is text.
[The kizz execute report](@/reference/execute-report.md) describes both formats and every JSON field.

### `PROGRAM`

The program to run and its arguments, after `--`.
Words after `--` that look like options, such as `-j8`, are arguments of the program.
The program is required: a missing `--`, or nothing after it, is a command-line error, with status 2.
The arguments need not be valid UTF-8.

### `-h`, `--help`

Prints the help of `kizz execute` and exits with 0.

### Exit statuses

* The program's exit code, or 128 plus the number of the signal that killed it, such as 143 for `SIGTERM`.
* 127 when the program is not found.
* 126 when it is found but cannot be run or started.
* 125 when kizz itself fails after it accepted the command line: the tracer failed, the report could not be written,
  or kizz's stack overflowed.
* 2 for a command-line error, such as a missing `--output` or a missing directory for it; then nothing runs.

### Examples

```sh
PATH=/usr/bin kizz execute --output=report.txt -- wc -w notes.txt
```

`wc` prints `4 notes.txt` to the terminal as usual, kizz exits with 0, and `report.txt` holds the report:

```text
kizz observation report, version 1, hierarchical
trace: complete
totals: commands 1, cached 0, processes 1, programs 1, paths 6, connections 0
paths by access: read 3, probe 2, list 0, write 0, exec 2, xattr 0

command 1: wc -w notes.txt
  program: /usr/bin/wc
  directory: /tmp/ref/demo
  outcome: exited with 0
  trace: complete
  process 1, pid 636204, exited with 0
    program /usr/bin/wc: wc -w notes.txt
      read:
        /etc/ld.so.cache: ok
        /lib/x86_64-linux-gnu/libc.so.6: ok
        /tmp/ref/demo/notes.txt: ok
      probe:
        /etc/ld.so.preload: ENOENT
        /usr/bin/wc: ok
      exec:
        /lib64/ld-linux-x86-64.so.2: ok
        /usr/bin/wc: ok
```

A program that is not found gives status 127, this error, and a report:

```sh
PATH=/usr/bin kizz execute --output=report.txt -- no-such-tool
```

```text
error: program `no-such-tool` was not found in PATH
```

Command-line errors give status 2 and run nothing:

```sh
kizz execute --output=missing/report.txt -- true
```

```text
error: the directory of --output does not exist: /tmp/ref/demo/missing
```

```sh
kizz execute --output=report.txt true
```

```text
Error: expected `PROGRAM` to be on the right side of `--`
```

## `kizz run`

Runs one task by its name, once, showing each command and its output as it runs, or, with `--quiet`,
printing what `kizz build` prints.

```text
kizz run [--no-cache] [--quiet] [--explain] [--fail-unchecked] [--cache-unknown-syscalls] [--offline]
         [--dns-server=<spec>]... [--output=<file>] [--compact] [--json] <name> [-- <arguments>...]
```

1. It checks `--output`, `--compact` and `--json`, then takes the cache lock for a moment and makes its clone of the cache,
   waiting as `kizz build` does.
2. It opens its clone and discovers every `kizz.md` under the current directory;
   a configuration error in any of them fails the run with 2.
3. It selects the task named `<name>` whose `kizz.md` is the fewest directory levels below the current directory.
   Two or more such tasks at that level are an error that lists each with its path,
   and a name that no task has is an error that lists the task names under the current directory.
4. It runs the task's program once, with the cache, as a build runs it, and with its arguments in `task.args`.
   No other task runs, and no pass follows, even when the program changes a file.
   Under `kizz run`, `task.selected` is an empty list.
5. It prints the unchecked exits, how the run ended and a summary, writes the report when `--output` is given,
   and [merges its clone](#the-clone-and-the-merge) into the cache, as `kizz build` does.

A command's `stdin` is what its `run()` gives, or `/dev/null`, as in a build,
except a command marked `interactive=True` in a task marked `interactive=true`, which has the terminal:
[interactive tasks](@/reference/command-line.md#interactive-tasks) below says how.
`kizz run` neither reads nor writes [`.kizz.json`](@/reference/kizz-json.md), and has no option for it.
As in a build, the `.kizz.json` of the current directory is never a dependency of the task's steps:
accesses to it are ignored and counted with the ignored accesses, and the listing of the current directory leaves out its entry.

### `NAME`

The name of the task, which the `name=` option of its info string gives, such as `greet` for `starlark name=greet`.
It is required.
[Running one task](@/guide/run.md) explains how the name is found.

### `ARGUMENTS`

The task's arguments, after `--`, which its program reads as `task.args`, a list of strings.
By default there are none, and `task.args` is an empty list.
Words after `--` that look like options, such as `--fix`, are arguments of the task.
A word after the name without `--` is a command-line error, and so is an argument that is not valid UTF-8; both exit with 2.
The arguments are not part of the task program's hash: they reach commands only through what the program does with them.
A program passes them all to a command with `run("cargo", "test", task.args)`, because `run()` expands a list in place:
each argument stays one word, and an empty `task.args` adds nothing.

### `--no-cache`

Runs every command of the task, as if each had `always = True`, and still records each result.
By default a command whose recorded inputs did not change is replayed from the cache.
No option forces caching: a command marked `always`, or of a task marked `cache=never`, runs whether or not it is given.

### `--quiet`

Prints what [`kizz build`](@/reference/command-line.md#output-of-a-build) prints, in place of the live output.
It is off by default.

* No command's output is shown as it runs, and no stored output is replayed from the cache.
* When the run ends: the task line and the line of each step that ran,
  or `ok: 1 task unchanged` when every step came from the cache; the block of a failing task; one line for each kind of warning;
  and the final line, `run succeeded`, `run failed` or `run interrupted`, then `1 task, F failed, R ran, C cached` and the time.
* With `--no-cache`, the status of the task and its steps is `always`.
* With `--verbose`, it adds what `--verbose` adds to a build: the `started` line of each step, its captured output,
  and the task's `print()` lines.
* A `print(..., debug=True)` line still goes to standard error at once.
* On a terminal, the live status line of a build is shown while a command runs.

It is written after `run`: the global `kizz --quiet run <name>` only leaves out the banner.
A `--quiet` after `--` is an argument of the task.
`--output`, `--compact` and `--json` still shape the observation report, with or without it.
Exit statuses do not change.

For a task marked `interactive=true`, `--quiet` is an error, with status 2,
because its interactive commands have the terminal and show their output as they run, which `--quiet` would hold.
The error names the option and the task, such as ``--quiet cannot run the interactive task `talk`: …``.
It is found once the task is selected, after the cache lock is taken, and before the terminal check; nothing of the task runs,
and the lock file is deleted.
The global `kizz --quiet run <name>` runs an interactive task.

### `--explain`

Prints the full reasons under the line of each command, instead of the one-line reason, as for `kizz build`,
and once the run ends every fetch of the task, remote modules and unchanged ones included, with how kizz decided it.
It is off by default.

### `--fail-unchecked`

Fails the task when its program leaves a non-zero exit or a signal unchecked, as for `kizz build`.
By default such an exit is a warning after the run.

### `--cache-unknown-syscalls`

Caches the results of commands that made a system call that the tracer does not know, as for `kizz build`.
By default such a result is not cached.

### `--offline`

Stops kizz's own fetches from asking upstream, and uses what the fetch store holds,
as for [`kizz build`](@/reference/command-line.md#offline).
It does not block the network access of the task's commands.
It is off by default.

### `--dns-server`

Adds DNS servers to the system resolver for kizz's own name lookups, as for [`kizz build`](@/reference/command-line.md#dns-server):
repeatable, each value a comma list, with the same spec syntax.
The servers add to each other and to those of [`KIZZ_DNS_SERVERS`](@/reference/environment.md#kizz-dns-servers),
and the system resolver is always used besides; neither the option nor the variable replaces anything.
An invalid spec in either source is a usage error with status 2 that quotes the spec and names its source, before anything runs.
The servers are never added to the network access of the task's commands, but they are allowed DNS servers,
as for [`kizz build`](@/reference/command-line.md#dns-server).

### `--output`

Writes an observation report of the run's commands to this file once the run ends: `--output=<file>` or `--output <file>`.
By default no report is written.

* The report has the format of `kizz execute`, which [the report reference](@/reference/execute-report.md) describes.
* Each command that ran is the root of its own process tree, in the order the commands ran.
* A cache hit is listed as cached, without observations, so `--no-cache` observes every command.
* The task program's own accesses are an entry of their own, such as the files that it writes with `fs.write`.
* The task's fetches, remote modules included, are listed after the task program with how kizz decided each,
  as [the report reference](@/reference/execute-report.md#fetches) says.
* A relative path is relative to the current directory.
  A path that names a directory, or a file in a directory that does not exist, is an error, with status 2,
  found before the cache lock is taken, so nothing waits and nothing runs.
* The report is written whether the run succeeded, failed or was interrupted,
  into an existing `<file>` in place or through a new hidden file renamed to a missing one,
  as `--output` of [`kizz execute`](#kizz-execute) says.
  It is not written when kizz could not run the task at all, such as for an unknown name.
* A report that cannot be written is an error; a run that otherwise succeeded then exits with 2, and any other status stays.
* For a task marked `interactive=true`, `--output` is an error, with status 2, because every command of the task runs untraced,
  so there is nothing to observe.
  The error names the option and the task, such as ``--output cannot run the interactive task `talk`: …``.
  It is found after `--quiet`'s, once the task is selected, and before the terminal check; nothing of the task runs,
  no report is written, and the lock file is deleted.

Only with `--output` does kizz ask the tracer for each command's process tree.

### `--compact`

Writes a compact report, which combines the observations of every process into one set.
It needs `--output`, and it is off by default, so the report is hierarchical.

### `--json`

Writes the report as JSON instead of text.
It needs `--output`, and it is off by default, so the report is text.
`--compact` or `--json` without `--output` is an error, with status 2.

### `-h`, `--help`

Prints the help of `kizz run` and exits with 0.

### Interactive tasks

A task marked [`interactive=true`](@/reference/kizz-md.md#interactive) runs only under `kizz run`.
Every command of such a task is untraced and runs every time,
and its `run` line gives the reason `the task is interactive, so the command is untraced and runs every time`;
the summary counts it among the commands that ran.
A command marked [`interactive = True`](@/reference/starlark.md#interactive) has the terminal as its standard input,
output and error; kizz captures and prints nothing of it while it runs.

* `--quiet` and `--output` are errors for the task, with status 2, as their entries above say.
* The terminal check: before any of the task's program runs, kizz checks that its own standard input is a terminal.
  Standard input that is closed, `/dev/null`, a pipe or a file fails the task, with status 1,
  before any command starts and without storing anything:
  ``the task `talk` is interactive and needs a terminal, but kizz's standard input is not a terminal``.
  The check depends on the mark of the task alone, also when its program would reach no interactive command.
  Standard output and standard error may be redirected; an interactive command then has what kizz has.
* The command stays in kizz's process group, which is the terminal's foreground group when kizz runs in the foreground.
* Signals while a command marked interactive runs, as [`kizz execute`](@/reference/command-line.md#kizz-execute) handles them:
  Ctrl-C and `SIGQUIT` belong to the command, which the terminal sends them to; kizz drops them, and the run goes on.
  `SIGTERM` and `SIGHUP` that kizz receives are forwarded to the command once; once the command has ended, nothing new starts,
  and kizz releases the lock and exits with 130.
  A signal that was ignored when kizz started stays ignored and is not forwarded.
  Ctrl-Z stops kizz with the command.
* A command that Ctrl-C kills ended by a signal like any other: its result has `rc = None` and `signal = 2`,
  `expect` fails the task with status 1, and the run is not interrupted.
* Outside a command marked interactive, also in an interactive task, signals act as for every task: Ctrl-C interrupts the run,
  with status 130, and `SIGTERM`, `SIGHUP` and `SIGQUIT` keep their default action.
* [`kizz why`](@/reference/command-line.md#kizz-why) shows each command of the task with that reason and how it ended,
  and for a command marked interactive, `output: none stored, the command was interactive and had the terminal`.
* A [`run(..., interactive = True)`](@/reference/starlark.md#interactive) in a task not marked `interactive=true` fails that task,
  with status 1, under `kizz run` and in a build alike:
  the message names the call and says that the task is not marked `interactive=true`, and the command never runs.

With this task:

````markdown
## Talk

```starlark name=talk interactive=true
env.inherit("PATH")
run("sh", "-c", 'printf "name? "; read n; echo "hello, $n"', interactive = True, expect = [0],
    inline_shell_reason = "an example prompt, which no installed program provides")
```
````

```sh
kizz --no-banner run talk
```

```text
run `sh -c printf "name? "; read n; echo "hello, $n"` (step 1): the task is interactive, so the command is untraced and runs every time
name? kizz
hello, kizz
run succeeded: kizz.md:3 (Talk); 1 command ran, 0 cached
```

Without a terminal:

```sh
kizz --no-banner run talk < /dev/null
```

```text
error: kizz.md:3 (Talk) failed:
  the task `talk` is interactive and needs a terminal, but kizz's standard input is not a terminal
failed: kizz.md:3 (Talk)
  it looked for no path that is missing
run failed: kizz.md:3 (Talk); 0 commands ran, 0 cached
```

### Output

With [`--quiet`](@/reference/command-line.md#kizz-run), the output is that of a build, as `--quiet` says above.
Without it:

* `run`, the command in backticks, its step and its one-line reason, as each command starts, then its output as it comes,
  as if every `run()` had `stream = True`.
* `cached`, the command and its step, for each cache hit, then its stored output.
* No line for a `run()` that fails before kizz records its step or asks the tracer to run it: a bare program name without `PATH`,
  an invalid `ignore` or `track` pattern, a `~/` pattern without `HOME`, or a failure of kizz's own state,
  such as a cache that it cannot read; the summary counts such a call neither as a command that ran nor as a cached one.
* A program that is not found or not executable, a command that cannot start, such as one whose `cwd` does not exist,
  and a tracer failure get their `run` line and are counted as commands that ran.
* With `split` capture, the default, a command's standard output goes to standard output and its standard error to standard error;
  with `merged` capture, its one stream goes to standard output.
* Unlike a build, which holds them: each line that the task program prints, at once; its failure, at once, on standard error;
  each warning, on standard error as it comes; and the warnings about unchecked exits after the run.
* Once the run ends, `fetched`, the fetch's kind and URL, the task, and how many files it changed,
  for each `fetch()` that wrote or removed files.
* A summary line: `run succeeded`, `run failed` or `run interrupted`, the task,
  and the number of commands that ran and that came from the cache.
* After it, on standard error, every warning again, in a summary.

On Ctrl-C, the run stops as a build does: nothing new starts, the running command receives the interrupt once,
its result is not cached, and kizz exits with 130.
While a command marked interactive runs, Ctrl-C belongs to that command instead,
as [interactive tasks](@/reference/command-line.md#interactive-tasks) says.

When kizz denies a network call of a command under [`network = False`](@/reference/starlark.md#network), or outside its list,
the run stops as a build does: kizz kills the command's process tree, starts nothing new, stores no record,
prints the failure with the denial and the step's network rules at once, and then, on standard error,
`the run stopped at a denied network call: it started nothing new, and the denied run was not recorded`;
the summary line is `run failed`, and kizz exits with 1:

```text
run `curl http://127.0.0.1:9/` (step 1): never run: there is no record for this step
error: kizz.md:3 (Download) failed:
  <the Starlark stack>
  error: run(): network call denied: connect to TCP 127.0.0.1:9 by /usr/bin/curl (process 845401): not allowed
  the step's network rules: network=False
   --> kizz.md:5:1
error: the run stopped at a denied network call: it started nothing new, and the denied run was not recorded
failed: kizz.md:3 (Download)
  it looked for no path that is missing
run failed: kizz.md:3 (Download); 1 command ran, 0 cached
```

### Exit statuses

* 0 when the task succeeds.
* 1 when it fails, also when kizz denied a network call of a command or a task marked `interactive=true` fails the terminal check.
* 2 for a command-line or configuration error, an unknown or ambiguous name, a cache that cannot be used,
  `--quiet` or `--output` for a task marked `interactive=true`, and a report that cannot be written after a run that succeeded.
  An overflow of kizz's stack, such as one in a task program that nests values too deeply, also exits with 2.
* 130 when Ctrl-C interrupts the run, or when a `SIGTERM` or `SIGHUP` was forwarded to a command marked interactive.

### Examples

```sh
kizz --no-banner run greet
```

```text
run `echo hello, world` (step 1): never run: there is no record for this step
hello, world
run succeeded: kizz.md:13 (Greet); 1 command ran, 0 cached
```

Run again, the command comes from the cache, and its stored output is replayed:

```text
cached `echo hello, world` (step 1)
hello, world
run succeeded: kizz.md:13 (Greet); 0 commands ran, 1 cached
```

With an argument and `--explain`, then with `--no-cache`:

```sh
kizz --no-banner run --explain greet -- kizz
```

```text
run `echo hello, kizz` (step 1)
  ran because:
    the arguments changed:
      old: echo hello, world
      new: echo hello, kizz
      word 3: `world` became `kizz`
hello, kizz
run succeeded: kizz.md:13 (Greet); 1 command ran, 0 cached
```

```sh
kizz --no-banner run --no-cache greet -- kizz
```

```text
run `echo hello, kizz` (step 1): `kizz run --no-cache` was given
hello, kizz
run succeeded: kizz.md:13 (Greet); 1 command ran, 0 cached
```

With `--quiet`, the run prints what a build prints, and the command's output is not shown:

```sh
kizz --no-banner run --quiet --no-cache greet -- kizz
```

```text
greet  kizz.md:13  always  OK  0.0s
  step 1  echo hello, kizz  OK
run succeeded: 1 task, 0 failed, 1 ran, 0 cached  0.1s
```

Run again with `--quiet`, the command comes from the cache, and nothing is replayed:

```text
ok: 1 task unchanged  0.0s
run succeeded: 1 task, 0 failed, 0 ran, 1 cached  0.0s
```

A report of the task named `count`, whose program writes a file with `fs.write`:

```sh
PATH=/usr/bin kizz --no-banner run --no-cache --output=run.txt count
```

```text
run `wc -w notes.txt` (step 1): `kizz run --no-cache` was given
4 notes.txt
run succeeded: kizz.md:5 (Count the words); 1 command ran, 0 cached
```

`run.txt` then holds:

```text
kizz observation report, version 1, hierarchical
trace: complete
totals: commands 1, cached 0, processes 1, programs 1, paths 7, connections 0
paths by access: read 3, probe 2, list 0, write 1, exec 2, xattr 0

command 1: wc -w notes.txt
  program: /usr/bin/wc
  directory: /tmp/ref/demo
  outcome: exited with 0
  trace: complete
  process 1, pid 635138, exited with 0
    program /usr/bin/wc: wc -w notes.txt
      read:
        /etc/ld.so.cache: ok
        /lib/x86_64-linux-gnu/libc.so.6: ok
        /tmp/ref/demo/notes.txt: ok
      probe:
        /etc/ld.so.preload: ENOENT
        /usr/bin/wc: ok
      exec:
        /lib64/ld-linux-x86-64.so.2: ok
        /usr/bin/wc: ok

task program: kizz.md:5 (Count the words)
  write:
    /tmp/ref/demo/out/count.txt: ok
```

Errors that exit with 2:

```sh
kizz --no-banner run nope
```

```text
error: no task named `nope` under `.`; the task names under `.` are: count, greet
```

```sh
kizz --no-banner run greet extra
```

```text
Error: expected `ARGUMENTS` to be on the right side of `--`
```

```sh
kizz --no-banner run --json greet
```

```text
error: --compact and --json shape the report that --output writes, so they need --output
```

## `kizz completions`

Prints a dynamic shell tab-completion setup script for `kizz`.

```text
kizz completions <bash|zsh|fish|elvish>
```

The generated script calls `kizz` dynamically on `Tab` to complete build tags, runnable task names
(with doc summaries), and `kizz why` task selectors (`<name>` and `<subdir>/<name>`).

### `SHELL`

Target shell: `bash`, `zsh`, `fish`, or `elvish`.

### `-h`, `--help`

Prints the help of `kizz completions` and exits with 0.

## `kizz skill`

Prints the agent skill for kizz: a short guide for AI agents to writing `kizz.md` and working with kizz,
which the [Agent skill](@/skill/_index.md) page shows.

```text
kizz skill [--install=<dir> [--force]]
```

It needs no `kizz.md` and no cache: it never opens the cache, and it never prints the banner.
The skill starts with its frontmatter, and names the version of the kizz that printed it.
For a frozen or customized copy, redirect it to a file and edit that, such as `kizz skill > path/SKILL.md`.

### `--install`

The skills directory to install the skill into: `--install=<dir>` or `--install <dir>`.
A relative path is relative to the current directory.
Kizz writes a stub skill to `<dir>/kizz/SKILL.md`, and creates `<dir>` and `<dir>/kizz` when they are missing.
The stub has the same frontmatter as the skill, and its body tells the agent to run `kizz skill` and to follow its output,
so it holds no rules of its own and never goes stale.

* A file that is already the stub, byte for byte, is left as it is, and nothing is written.
* Any other existing path there is refused, with status 2, unless `--force` is given.
  A path that `--force` cannot write, such as a directory, still fails with status 2.
* The stub is written as [`--output` of `kizz execute`](#kizz-execute) writes its report: an existing file in place,
  following a symlink, and a missing file through a new hidden file renamed to it.

### `--force`

Overwrites a `<dir>/kizz/SKILL.md` that is not the stub.
It requires `--install`; without it, it is an error, with status 2.
It is off by default.

### `-h`, `--help`

Prints the help of `kizz skill` and exits with 0.

### Output

* Without `--install`: the skill, on standard output.
* After writing the stub: `wrote <dir>/kizz/SKILL.md`.
* When the file is already the stub: `<dir>/kizz/SKILL.md is already the kizz skill stub`.

### Exit statuses

* 0 when the skill was printed, the stub was written, or the file was already the stub.
* 2 for `--force` without `--install`, for an existing file that is not the stub without `--force`,
  and for a directory or file that cannot be created, read or written.

### Examples

```sh
kizz skill --install .agents/skills
```

```text
wrote .agents/skills/kizz/SKILL.md
```

Run again, it finds the stub and writes nothing:

```text
.agents/skills/kizz/SKILL.md is already the kizz skill stub
```

If `.agents/skills/kizz/SKILL.md` holds a skill of your own, it refuses, with status 2:

```text
error: .agents/skills/kizz/SKILL.md exists and is not the kizz skill stub; pass --force to overwrite it
```

## `kizz graph`

Planned: `kizz graph` will show the learned task graph, the order in which tasks consume what other tasks write.
Today the command is parsed but not implemented: it prints that it is not wired to behavior yet and exits with 2.
It takes no option or argument besides help.
[Planned features](@/guide/planned.md) describes it.

```sh
kizz --no-banner graph
```

```text
command scaffolded: graph
Show the learned task graph.
target: <none>
This command is parsed but not wired to behavior yet.
```

### `-h`, `--help`

Prints the help of `kizz graph` and exits with 0.

### Exit statuses

* 2, until the command is implemented.

## `kizz image`

Planned: `kizz image` will build container images, reusing each layer while what its steps read has not changed.
Today the command is parsed but not implemented: it prints that it is not wired to behavior yet and exits with 2.
It takes no option or argument besides help.
[Planned features](@/guide/planned.md) describes it.

```sh
kizz --no-banner image
```

```text
command scaffolded: image
Build container images.
target: <none>
This command is parsed but not wired to behavior yet.
```

### `-h`, `--help`

Prints the help of `kizz image` and exits with 0.

### Exit statuses

* 2, until the command is implemented.
