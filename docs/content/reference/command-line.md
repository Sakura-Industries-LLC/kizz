+++
title = "Command line"
weight = 1
+++

This page documents every `kizz` command and option, including behavior, defaults, and exit statuses.

## Overview

```text
kizz [--color=<auto|always|never>] [--banner] [-v] <command> ...
```

Available commands:

* [`kizz build`](#kizz-build) runs tasks matching one or more build tags.
* [`kizz why`](#kizz-why) explains why each command in the most recent build ran or was cached.
* [`kizz list`](#kizz-list) lists runnable tasks and build tags discovered under the current directory.
* [`kizz cache clean`](#kizz-cache-clean) and [`kizz cache reset`](#kizz-cache-reset) clean up the cache,
  and [`kizz cache optimize`](#kizz-cache-optimize) compacts it.
* [`kizz execute`](#kizz-execute) runs any program under the tracer and writes a report of what it touched.
* [`kizz run`](#kizz-run) runs one runnable task by name.
* [`kizz completions`](#kizz-completions) prints shell tab-completion scripts for bash, zsh, fish, and elvish.
* [`kizz skill`](#kizz-skill) prints the agent skill for kizz, and `--install` writes a stub of it into a skills directory.
* [`kizz graph`](#kizz-graph) and [`kizz image`](#kizz-image) are planned: they are parsed, but not implemented yet.

Each section below covers a command's synopsis, options, positional arguments, output, exit statuses, and examples.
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

Kizz writes normal command output to standard output and errors, warnings, and prompts to standard error.
During a build, failures and warnings are held and printed once on standard output when the build ends.
Output from [`print(..., debug=True)`](@/reference/starlark.md#debug) goes to standard error immediately.
Errors start with `error:` and warnings start with `warning:`.
Outside a build, warnings are repeated in a summary at the end.
If a write fails (for example, to a closed pipe), kizz ignores the write error and continues with its normal exit status.

Shared exit statuses:

* 0 on success.
* 1 when a task fails in `kizz build` or `kizz run`, including when kizz denies a network call.
* 2 for a command-line error, a `kizz.md` configuration error, an unusable cache, or a planned command.
* 130 when Ctrl-C interrupts `kizz build` or `kizz run`.

`kizz execute` exits with the status of the program it runs instead; see [its section](#kizz-execute).

## `kizz` and its global options

Global options work with every command.
You can place them before the command or among the command's own options and arguments, but not after `--`.

```text
kizz [--color=<auto|always|never>] [--banner] [-v] <command> ...
kizz --help
kizz --version
```

If the command line fails to parse (for example, due to an unknown command or option),
kizz prints `Error:` with the reason and exits with status 2.
Running `kizz` without a command prints `Error: expected` and `` `COMMAND ...` `` and exits with status 2.

### `--color`

Controls whether kizz styles its own output with color and bold text: `--color=auto`, `--color=always`, or `--color=never`.
`--color auto` (with a space) also works; any other value is a command-line error.

* `auto` (default): styles both standard output and standard error only when standard output is a terminal and `NO_COLOR` is unset.
  Standard error follows standard output, whether or not standard error is a terminal itself.
  Other environment variables still apply based on standard output: `TERM` unset or `dumb`, or `CLICOLOR=0`, disables color,
  while `CLICOLOR_FORCE` set to anything other than `0` forces color on both streams regardless of other settings.
  See [Environment variables](@/reference/environment.md) for details.
* `always`: styles both streams regardless of terminal detection or environment variables (including `NO_COLOR`).
* `never`: disables styling on both streams.

This option affects only kizz's own output; command output and task `print()` lines are never styled.
When styling is enabled, builds show `OK` in green, `FAIL` in red, each status in its category color, `file:line` and timings dim,
warning lines in yellow, and failure block headers bold (with `FAIL` in bold red).

`--color` does not control the startup banner or the live status line of `kizz build`,
which depend on terminal detection rather than color: `--color always` on a pipe prints neither,
and `--color never` on a terminal still prints both (when `--banner` is passed).

### `--banner`

Show the ASCII startup banner when writing to a terminal.
Off by default.

### `-v`, `--verbose`

Prints extra detail.
Off by default.

* In `kizz build`:
    * Prints a line with status `unchanged` for each fully cached task instead of summarizing them as a count,
      and prints a `cached` line for each cached step of a task that ran.
    * When a step starts, prints `task  step N  command  started`.
    * When a step ends, prints its step line, status details,
      any [`inline_shell_reason`](@/reference/starlark.md#inline-shell-reason) as `inline shell reason: <text>`, DNS lookups,
      softly refused calls, and captured output (each line prefixed with `task: `).
    * Each DNS lookup is printed as `looked up <name>: <addresses>`, `no address`, or `refused, <reason>`,
      followed by `(N lookups)` when queried more than once, matching [`kizz why`](#kizz-why).
      If a command looked up more than 1024 distinct names,
      kizz prints the first 1024 lines plus `+N more lookups of names past the first 1024`.
    * Each softly refused call (such as a `connect` to port 853) is printed as `refused softly: <target>: <kind>`.
      When a Unix socket path resolves to another path for a `sockets` pattern list, both paths are shown,
      such as `refused softly: unix /tmp/link.sock (resolved to /run/s.sock): Unix socket not allowed`.
      Cached steps do not print these diagnostic lines.
    * When a task finishes, prints its `print()` lines with the `task:` prefix, followed by the task line.
    * Without `--verbose`, a build does not print command output or `print()` lines unless the task fails.
* In `kizz build`, prints status details (the reason and its list) once under the line carrying the status; see [Details](#details).
  Lists longer than 20 entries show the first 20 followed by `… and N more`.
  Without `--verbose`, progress lines show only the short status.
* In `kizz build`, `kizz run`, and `kizz why`, includes environment variable values and `stdin` text in reasons.
  Without `--verbose`, reasons name changed variables without printing their values, because values may be secrets.
* In `kizz why`, shows recorded machine state for every part
  (not only parts named by each step) and the full stored output of every step (not only line counts).
* In `kizz run`, prints `inline shell reason: <text>` under each executed step
  that specified an [`inline_shell_reason`](@/reference/starlark.md#inline-shell-reason).

Other commands ignore `--verbose`.

### `-h`, `--help`

Prints the command list and global options to standard output and exits with status 0 without running any command.
Each command also accepts its own `-h` and `--help`, such as `kizz build --help`.

### `-V`, `--version`

Prints kizz's version (such as `Version: 0.0.9`) to standard output and exits with status 0 without running any command.
This option works only before a command.

## `kizz build`

Runs tasks matching the given build tags discovered in the current directory and below, tracing and caching every command.

```text
kizz build [--explain] [--cache-unknown-syscalls] [--fail-unchecked] [--offline] [--dns-server=<spec>]...
           [--json] [--output=<file>] [--no-preload] [--no-save-preload] [--max-passes=<N>]
           [--sequential | --parallel] <tags>
```

1. Without a tag, `kizz build` discovers tasks, prints an error listing the available tags, and exits with status 2.
2. It acquires the cache lock briefly (not for the whole build).
   If another kizz process holds the lock,
   `kizz build` prints `waiting for the kizz cache, which is in use by` followed by the holder and waits.
   Under the lock, it merges any leftover results from crashed builds or runs
   (see [below](#the-clone-and-the-merge)),
   copies the cache database into a private clone under `<cache>/clones/`, and releases the lock.
3. It opens its clone, discovers every `kizz.md` under the current directory, and selects tasks matching the tags.
   If `.kizz.json` exists in the current directory,
   it reads [`.kizz.json`](@/reference/kizz-json.md) for the initial order of tasks not yet in the cache.
4. It runs the selected tasks in passes until a pass does not run any commands and no task program changes any file
   (see [the kizz.md page](@/guide/kizz-md.md)).
   A failed task does not stop the build: every pass still runs every selected task.
   Results are written to the private clone, so concurrent builds, runs, and `kizz why` do not see them yet.
5. If the build succeeds and the learned task order differs from `.kizz.json`, it writes the updated order to `.kizz.json`.
6. It prints the summary count of fully cached tasks, any failure blocks, warnings, and the final summary line,
   and writes the records file if `--output` was given.
7. It acquires the cache lock again, merges its clone into the shared cache, deletes the clone, compacts the database if due,
   and releases and deletes the lock file.
   Builds interrupted with Ctrl-C also merge their clone.
   Any notice about the merge is printed on standard error after the final line.

A configuration error in any `kizz.md` under the current directory stops the build before any task runs.
If a tag matches no tasks, kizz prints a warning listing the available tags before the final line and succeeds with zero tasks.

The [`.kizz.json`](@/reference/kizz-json.md#never-a-dependency) file in the current directory is never a dependency of any step
or task:

* Accesses to it are excluded from step records and counted with ignored accesses.
* Writing to it from a command does not create a last-writer entry or a learned-order edge.
* Writing to it from a task program fails the task, because kizz owns the file.
* Directory listings of the current directory omit it when recorded and compared.

As a result, creating, modifying, or deleting `.kizz.json` never triggers a rerun.
This rule is built in and cannot be toggled by any option, `kizz.md` setting, or ignore pattern.
A `.kizz.json` in any other directory (including subdirectories) is treated as an ordinary file.

### The clone and the merge

Builds and runs sharing a cache do not block each other while tasks execute:
each holds the cache lock only while creating its clone and merging it back.
Running two builds in the same working tree simultaneously is still unsafe, because their commands can overwrite each other's files.

* During merge, for each entry the build wrote or deleted,
  kizz keeps whichever value is newer between the build and the shared cache,
  so the most recent execution or restore wins and each step record wins or loses as a unit.
  Entries under a path reset by `kizz cache reset` after the clone was created are dropped.
  A suboptimal merge choice at worst causes a rerun,
  because a cached step record is reused only when every recorded input matches disk.
* Once the merge completes, the build's results become visible to `kizz why` and to subsequent builds and runs.
* If a build or run crashes or is killed before merging, its clone remains on disk; the next build or run merges and deletes it.
* If merging fails, kizz prints `this run's results were not merged into the cache yet:` with the reason to standard error
  and keeps the clone for the next build or run to retry.
  After three failed attempts, the clone is dropped with a notice.
  Clones from a cache that was subsequently wiped with `kizz cache reset --all`, or whose schema version or identity changed,
  are dropped with a notice.
  Merge failures do not change the build's exit status.
* Recovered clones that fail to merge or delete emit a notice on standard error naming the clone directory;
  successfully recovered clones are silent.
* Setting [`KIZZ_CACHE_TIMINGS=1`](@/reference/environment.md#kizz-cache-timings) prints clone and merge timings.

### `TAG`

One or more build tags separated by spaces, such as `kizz build fix ci`.
Tag names use ASCII letters, digits, `_`, and `-`, and match case-insensitively.
Passing `--help` after one or more tags
(`kizz build ci --help`) renders any `## Tag: <name>` Markdown documentation alongside the matching tasks.
Without any tag, `kizz build` exits with status 2 and lists the available tags.

### `--explain`

Prints the full rerun or cache reason under every step line
(including cached steps),
and prints a line at the start of each pass after pass 1 explaining why another pass is running
(a command ran, a task program changed a file, or both).
Each cached command is listed once, the first time the build reaches it, under its task's `unchanged` line if the task did not run.
It also prints every fetch made by a task program
(including remote modules)
as `fetched`, with its kind, URL, task, and cache decision (including unchanged fetches), matching `kizz why`.
By default, kizz prints only tasks that ran, summarizes fully cached tasks as a single count, and does not narrate passes.
See [Caching](@/guide/caching.md) for all reasons and [Seeing what was fetched](@/guide/fetching.md#seeing-what-was-fetched)
for fetch decisions.

### `--cache-unknown-syscalls`

Caches results for commands that invoked a system call unknown to the tracer.
By default, those results are not cached, so the command reruns on the next build.
Either way, kizz warns about each such command
(listing the unknown syscall numbers)
under the `system calls the tracer does not know (cached only with --cache-unknown-syscalls)` summary line in [Warnings](#warnings).
This option is not part of a step's key, so results cached with it are reused by later builds regardless of whether the flag is set.

### `--fail-unchecked`

Fails a task if its program leaves a non-zero exit code or signal unchecked
(the `run()` call has no `expect`, and the program neither read `result.rc` / `result.signal` nor encoded the result).
The task fails when its program ends, and its failure block lists each unchecked command, how it ended, and its captured output.
By default, unchecked exits do not fail the task; instead,
kizz warns about each unchecked exit in the final settled results under the `unchecked non-zero exits (--fail-unchecked fails them)`
line in [Warnings](#warnings).
Off by default.
See [the kizz.md page](@/guide/kizz-md.md) for how task programs check results.

### `--offline`

Prevents kizz's own fetches (remote modules and `fetch()`) from contacting upstream servers: no remote checks occur,
`ttl` is ignored, and kizz uses only what is already in the cache's fetch store.
This flag does not block or allow network access for traced commands,
which is still controlled by each step's [`network`](@/reference/starlark.md#network) argument.

* Sources already in the fetch store are reused with no network request,
  so offline builds work only for content fetched previously on this machine.
* If `fetch()` requests a source not in the store,
  kizz uses an existing destination file or mirror directory read-only and records nothing in the cache;
  a missing destination fails the task.
  When `sha256=` is set, kizz verifies the existing file: a match succeeds silently, and a mismatch fails the task with both hashes.
  Without `sha256=`, the destination is used unverified with a warning.
* Vendored mirrors are verified against `.kizz.vendor`; only mismatched files trigger warnings.
* A remote module missing from the store fails the task with an error naming its URL.
* The next online build resumes normal checks: sources still fresh by `ttl` or immutable in the store are not rechecked,
  and mirrors are updated as usual.

Off by default, and not part of a step's key.
See [Working offline](@/guide/fetching.md#working-offline) for usage details.

### `--dns-server`

`--dns-server=<spec>` adds extra DNS servers alongside the system resolver for kizz's own hostname lookups
(resolving hostnames in [`network`](@/reference/starlark.md#names-in-rules) rules).
The flag is repeatable, and each value accepts a comma-separated list, such as `--dns-server=doh:1.1.1.1,dot:9.9.9.9,8.8.8.8`.
Each spec has the form `[udp:|tcp:|dot:|doh:]IP[:port][#tls-name]`:

* No prefix uses plain DNS on port 53 over UDP, falling back to TCP on truncation; `udp:` and `tcp:` force that transport.
* `dot:` uses DNS over TLS (default port 853).
* `doh:` uses DNS over HTTPS at `/dns-query` (default port 443).
* IPv6 addresses with a port must be bracketed, e.g. `[2001:db8::1]:53`.
* TLS verifies the server certificate against the IP address unless `#tls-name` specifies a hostname to verify instead,
  such as `dot:9.9.9.9#dns.quad9.net`.
  `#tls-name` requires `dot:` or `doh:`.

Repeated `--dns-server` flags and [`KIZZ_DNS_SERVERS`](@/reference/environment.md#kizz-dns-servers) combine into a deduplicated
union alongside the system resolver (`/etc/resolv.conf` and `/etc/hosts`); neither replaces the other.
An invalid spec in either source (such as `9.9.9.9.9`) exits with status 2 before anything runs, even if the other source is valid.
These servers are used only for kizz's own lookups and are never added to a command's allow-list,
though commands under `network = True` or `kizz execute` may forward port-53 queries to them without a separate rule
(see [DNS lookups](@/reference/starlark.md#dns-lookups)).
If no resolver can resolve a hostname in a rule, that step fails (see [Failures](#failures)).
Resolvers start lazily on the first hostname lookup, so builds without lookups do not spawn resolver threads.
Not part of step keys, so changing DNS servers never invalidates cached steps.

### `--json`

Writes the build's structured records to standard output as JSON Lines instead of text output: one JSON object per line,
starting with `build` and ending with `summary`, with `task` records for every selected task, `step` records for every step,
and held failures and warnings.
See [The kizz build records](@/reference/build-report.md) for every record and field.
Nothing else is written to standard output: no banner, no live status line, and no color (even with `--color always`).
Standard error still receives kizz's own errors and `print(..., debug=True)` lines.
Unlike `kizz run --json`, `kizz build --json` does not require `--output`.

### `--output`

`--output=<file>` writes the same JSON Lines records as `--json` to `<file>`
(in an existing directory) when the build finishes, whether it succeeded, failed, did not settle, or was interrupted.
If `<file>` already exists, it is overwritten in place; otherwise, kizz writes a new hidden file and renames it to `<file>`
(see `--output` under [`kizz execute`](#kizz-execute)).
Standard output keeps normal text output; passing `--json` as well writes the records to both.
If `<file>` is a directory or its parent directory does not exist, kizz exits with status 2 before taking the cache lock,
so nothing waits or runs.
If writing the file fails, a build that would otherwise have succeeded exits with status 2; any other exit status is preserved.
See [The kizz build records](@/reference/build-report.md) for the schema.

### `--no-preload`

Skips reading [`.kizz.json`](@/reference/kizz-json.md) for initial task ordering and ignores any errors in it.
With an empty cache, the build runs tasks in discovery order.
A successful build still updates `.kizz.json` unless `--no-save-preload` is also passed:
kizz derives the order from the cache alone and reads `.kizz.json` only when saving to preserve unknown sections
(replacing an invalid file silently).
Off by default, and not part of step keys, program hashes, or records.

### `--no-save-preload`

Never creates or modifies [`.kizz.json`](@/reference/kizz-json.md).
The file is still read for task ordering, and its warnings are still reported.
Recommended in CI so builds never modify the working tree.
Combining `--no-preload` and `--no-save-preload` avoids opening `.kizz.json` altogether.
Off by default, and not part of step keys, program hashes, or records.

### `--max-passes`

`--max-passes=N` stops a build that has not settled if pass `N` still did work (including the confirming pass).
For example, with `--max-passes=1`, a build succeeds only if nothing runs.
`N` must be an integer `>= 1`; `0`, negative numbers, or non-integers exit with status 2 before anything runs.
By default, the limit is 10 when every selected task is already known
(from a cache task record or an edge in [`.kizz.json`](@/reference/kizz-json.md));
otherwise, on a learning run, it is `max(10, selected_tasks + 1)`.
Passing `--max-passes` overrides either default.
A build can also stop earlier if two consecutive passes leave the same tasks unsettled; see [Failures](#failures).
Not part of step keys, program hashes, or records.
`kizz run` does not have this option.

### `--sequential`

Runs one task at a time.
This is the default.
`--sequential` and `--parallel` are mutually exclusive; passing both is a command-line error.

### `--parallel`

Planned: `--parallel` will run independent tasks concurrently.
Currently the parser accepts it, but `kizz build --parallel` prints `error: parallel execution is not implemented yet`
(with the rest of that message), runs nothing, and exits with status 2.
See [Planned features](@/guide/planned.md).

### `-h`, `--help`

Prints the help for `kizz build` and exits with status 0.

### Output

Standard output receives progress lines, failure blocks, warnings, and the final summary line;
see [Output of a build](#output-of-a-build), [Failures](#failures), and [Warnings](#warnings) below.
With `--json`, standard output receives JSON Lines records instead, and `--output` writes those same records to a file
(see [The kizz build records](@/reference/build-report.md)).

* Each time a task runs and finishes, kizz prints the task line followed by one step line for each fetch that changed files
  and each command that ran.
  A task counts as having run in a pass if any of its commands ran, a fetch changed files, its program modified a file,
  or it failed in a way not already reported in an earlier pass.
* After the last progress line, `ok: N tasks unchanged  T` summarizes fully cached tasks
  (tasks that never ran in the build) and the time spent checking them; this line is omitted when `N` is 0.
  With `--verbose`, each fully cached task prints its own `unchanged` line instead of the summary count,
  and each cached step of a task that ran prints a `cached` line.
* No step line is printed when `run()` fails before recording a step or invoking the tracer—for example,
  a bare program name without `PATH`, an invalid `ignore` or `track` pattern, a `~/` pattern without `HOME`, an internal state error
  (such as an unreadable cache), or a step repeated after a tracer failure in an earlier pass.
  In those cases, the task line reports `FAIL`.
* A missing or non-executable program, a command that cannot start
  (such as a missing `cwd`), and a tracer failure all get their own step line with `FAIL`.
* Command output is never streamed during a build, regardless of `stream`.
  With `--verbose`, a step's captured output is printed after the step finishes.
* On a terminal only, kizz displays a single live status line (`running <task>: <command>`) truncated to the terminal width.
  It is drawn when a step starts and erased before any other line is printed on either stream.
  This line still appears with `--color never` or `NO_COLOR`, because it depends on terminal detection rather than color.
  Non-terminal output (pipes or files) contains no carriage returns and, without color, no escape sequences.
* Task `print()` output is buffered during the build and shown only with [`--verbose`](@/reference/command-line.md#v-verbose)
  or inside a failing task's failure block.
  Lines from [`print(..., debug=True)`](@/reference/starlark.md#debug) go directly to standard error
  as `<task>  <file>:<line>  pass N: <text>` in every pass.
* Failure details and warnings are held while the build runs; only `FAIL` on the task and step lines appears immediately.
* After the `ok:` line, standard output shows one failure block per task still failing when the build ends,
  ordered by when they failed in the last pass (see [Failures](#failures)).
  Tasks that failed in an earlier pass and later succeeded do not get a failure block.
* If the build did not settle, standard output prints the reason where failure blocks appear.
* After the failure blocks and before the final line, standard output prints warnings: first any build-wide warnings in full,
  then one summary line per warning category (see [Warnings](#warnings)).
* The final line is always the last line of standard output: `build succeeded`, `build failed`, `build did not settle`,
  or `build interrupted`, followed by `: T tasks, F failed, R ran, C cached`,
  an optional `; intermediate failures: N` if tasks failed in an earlier pass and later recovered, and the total build duration.
  `T` is the number of selected tasks, `F` is the number failing at the end, `R` is the number that ran in any pass,
  and `C` is the number that were fully cached.

#### Output of a build

A task line has the form `task  file:line  [pass N]  status  OK|FAIL  this-time[ / last-time]`.
A step line is indented by two spaces: `step N  command  status  OK|FAIL  time`.
A fetch that changed files prints ``fetch  <kind> `<URL>`  changed N files (W written, R removed)  OK|FAIL  time``,
with the URL in backticks (matching every other line that names a fetch).

* When standard output is not a terminal, fields are separated by exactly two spaces with no padding.
  On a terminal, the time column on task lines, step lines, the `ok:` line,
  and the final line is right-aligned to the terminal width; lines wider than the terminal keep two spaces before the time.
* `task` is the task's name, falling back to its heading or `file:line`.
  `file:line` is the `kizz.md` path relative to the current directory and the line number of its opening fence.
* `pass N` appears after `file:line` only from pass 2 onward.
* A step's command joins its arguments with spaces on one line, escapes control characters,
  and middle-truncates commands longer than 72 characters to the first 36 characters, `…`,
  and the last 35 characters so the program and trailing arguments stay visible.
  Lengths are counted in Unicode characters, never splitting a character.
* Statuses are not duplicated unnecessarily: when a task has exactly one step line and its status matches the task's status,
  the step line omits the status (`step N  command  OK|FAIL  time`).
  If there are two or more step lines, a fetch line, or a step status different from the task's,
  every step line includes its status.
* `OK` or `FAIL` indicates whether the task run or step succeeded or failed.
* A step's time is its command duration; a task's time is the sum of its executed steps (including fetches).
  `/ last` is appended with the previous duration when the two differ by more than 20% and by more than 1 s.
  Durations format as `0.4s`, `41.2s`, `1m12s`, or `1h02m`; step durations under 0.1 s are omitted.

Every status comes from a fixed vocabulary—either the short status alone or the status with a count, never a path, name,
or explanation phrase:

| Status | When |
| --- | --- |
| `new` | The step has no cached record and has never run. |
| `changed (<counts>)` | Inputs changed: for each summary access kind with at least one changed path, in strength order, the count and kind, such as `changed (2 read, 1 probe)` or `changed (1 missing)`. |
| `program changed` | The task program changed. |
| `args changed` | The command arguments changed. |
| `env changed (N variables)` | The environment changed: `N` variables were added, removed, or modified. |
| `options changed (N options)` | `N` run options changed among `cwd`, `stdin`, `capture`, `ignore`, `track`, `timestamps`, `machine`, and `untraced`. |
| `machine changed (N names)` | The machine state named by the step changed (`N` values). |
| `always` | The command is marked `always`, its task is marked `cache=never`, or `kizz run --quiet --no-cache` was passed. |
| `untraced` | The command runs untraced. |
| `uncacheable`, `uncacheable (N files)`, `uncacheable (N system calls)` | The previous run could not be cached; the count is either files modified externally while the command ran after being read, or unknown system calls invoked by the command. |
| `failed before` | The task failed again from the cache without running any commands. |
| `denied` | The tracer denied a network call not allowed by the step's `network` policy: the build stopped and did not record the run. |
| `unchanged` (task), `cached` (step) | Nothing changed; the result came from the cache. |

* Counts appear whenever the reason has an associated list, using singular form for 1 (e.g., `changed (1 read)`).
  Counts in `changed` are grouped by summary access kind
  (see [Access kinds of a changed input](#access-kinds-of-a-changed-input));
  access kind names are never pluralized, and kinds with zero changes are omitted.
* If a step has multiple reasons, kizz displays the first one in table order.
* A task's status is the status of its first executed step.
  If a task did not run any commands, it shows `program changed` when its program modified a file or failed outside a command
  (such as `fail()` or a `run()` that failed before starting),
  `failed before` when it failed again from cache, or `changed (N files)` when only a fetch modified files
  (counting files written by the fetch rather than changed inputs).
* Status details appear only with [`--verbose`](@/reference/command-line.md#v-verbose),
  [`--explain`](@/reference/command-line.md#explain), and [`kizz why`](#kizz-why).
* With color enabled ([`--color`](@/reference/command-line.md#color)), statuses are colored by category
  (including their counts):
  `new` and `… changed` in cyan, `always` and `untraced` in magenta, `uncacheable` and `failed before` in yellow,
  and `unchanged` and `cached` dim.

For example, when an external process modifies 2 files after a command reads them
(making the previous run uncacheable), default output prints:

```text
build-release  kizz.md:12  uncacheable (2 files)  OK  41.2s
  step 1  cargo build --release  OK  41.2s
```

With `--verbose`, after the `started` line, step line, and output, kizz prints the task line and its detail:

```text
build-release  kizz.md:12  uncacheable (2 files)  OK  41.2s
  ran because:
    the previous run could not be cached: 2 files changed after the command read them:
      `src/lib.rs`: changed by something else while the command ran
      `src/main.rs`: changed by something else while the command ran
```

A file that the command itself reads and rewrites does not make the result uncacheable;
see [Access kinds of a changed input](#access-kinds-of-a-changed-input) for how self-rewrites are explained.

#### Details

Status details printed by `--verbose`, `--explain`, and `kizz why` follow one consistent layout: the reason on its own line
(ending with `:` if a list follows),
then each list entry indented by two additional spaces—the path in backticks
(or the item name), followed by `: <note>` when applicable (such as `changed by something else while the command ran`).
Changed-input entries prefix the path with its access kinds (see below).
Lists are never comma-joined on a single line: changed inputs, files modified during execution, unknown syscalls,
environment variables, machine values, options, patterns, and
(in `kizz why`) untracked `/proc` and `/sys` accesses and network connections all appear one entry per line.
Under `--verbose`, lists longer than 20 entries show the first 20 followed by `… and N more`;
`--explain` and `kizz why` print every entry.

#### Access kinds of a changed input

Every changed-input entry in `kizz why`, `--explain`, and `--verbose` starts with how the command accessed the path
(its access kinds), followed by the path in backticks, `: <change>`, and `; last written by <writer>`:

```text
ran because:
  2 inputs changed:
    read   `src/lib.rs`: content changed (hash differs); last written by something outside kizz
    probe  `/run/.containerenv`: metadata only, not read, so not hashed: inode 1234 → 5678, modified 1764756131.000000000 → 1764756463.000000000; last written by something outside kizz
```

* Access kinds in order of strength are `read`, `exec`, `list`, `xattr`, `probe`, `missing`, `write`, and `unknown`.
  A path accessed in multiple ways joins all its kinds with `+` in strength order
  (e.g., `read+probe`); the first kind is the summary kind counted in statuses and recorded as `kind`.
* `missing` marks a path that the command looked for, did not find, and that now exists.
* `write` appears only for an input that the command also wrote (a self-inflicted rerun) or only wrote.
* `unknown` is used when a record does not store an access kind; it never causes an explanation to fail.
* Access kinds are space-padded to the widest entry in the list, followed by two spaces before the path.

The change description takes one of these forms:

* `content changed (hash differs)`, or `the program changed (hash differs)` when the summary kind is `exec`.
* For a file that was not read, `metadata only, not read, so not hashed:` followed by comma-separated `name old → new` diffs in this
  order: `size`, `modified`, `changed`, `inode`, `device`, `mode` (four octal digits), and `owner` (`uid:gid`).
  Timestamps are seconds since the Unix epoch with nine decimal places.
* For any other change on a `probe` input, `not read, so not hashed:` followed by the change.
* `looked for and not found, now appeared`.
* ``entries changed: + `name`, - `name`, ~ `name` `` for added, removed, or type-changed directory entries
  (up to 10 of each plus `and N more`), `entries changed` alone when names were not recorded, or `order of entries changed`.
* `extended attributes changed:` followed by attribute names in the same format, or alone when names are unknown.
* `type file → directory`, or `type changed` when kizz cannot determine both types.
* Otherwise, `disappeared`, or a description of what changed in size, permissions, owner, timestamps, or symlink target
  (such as `size changed from 14 to 19 bytes` for a read file whose size changed).

In `kizz run`, the one-line reason shows the first changed input as `` <kinds> `path`: <change> ``
(for example, `` read `src/lib.rs`: content changed (hash differs) ``)
and summarizes any remaining ones as `, and 2 more inputs changed`.

When a command reads or executes a file and then rewrites it during the same run, the step is still cached.
Kizz compares the file's content before the command's first write with its content after the run,
and lists such files under `rewrote N of its own inputs:`:

```text
rewrote 2 of its own inputs:
  read+write  `mise.toml`: rewritten by this command, content changed; runs again next pass
  read+write  `mise.lock`: rewritten by this command with the same content
```

If the rewritten content changed, the step reruns on the next pass with status `changed (1 read)` and the entry
`` read+write  `mise.toml`: rewritten by this command, content changed; last written by this command on its previous run ``.
If an external process modifies the file between the command's read and its write,
that is a race and produces the uncacheable reason `changed by something else while the command ran`.

#### Access kinds and excluding a path

Kizz reports how a command used each changed path,
but never guesses whether excluding it with an [`ignore`](@/reference/starlark.md#ignore) pattern is safe—only you know how the
command uses that path.
The `.kizz.json` file in the directory where kizz runs is the sole exception, excluded automatically by kizz itself
(see [`kizz build`](#kizz-build)).
Use this table as a guide when deciding whether to ignore a path:

| Kind | What the command did with the path | What a change can mean for its result | What an ignore pattern gives up |
| --- | --- | --- | --- |
| `read` | Read its content. | The content reached the command, so its output can differ. | Rerunning when the content changes, which can leave stale results. |
| `exec` | Ran it as a program, or the kernel loaded it to run one. | A different executable ran, so the result can differ. | Rerunning when the program changes, such as after a tool update. |
| `list` | Listed the directory's entries. | The command saw which entries exist and may act on them (e.g., globs or searches). | Rerunning when files are added to or removed from the directory. |
| `xattr` | Read or listed its extended attributes. | The command saw the attributes and may act on them. | Rerunning when an attribute changes. |
| `probe` | Checked only existence or metadata without reading content. | Often nothing; a change matters only if the command acts on metadata such as size or mtime. | Rerunning on metadata changes; content changes on a probed-only path appear here as metadata changes. |
| `missing` | Looked for it and did not find it. | Now that it exists, the command may find it and change behavior (e.g., loading a config file). | Rerunning when the path appears, so the command never picks up the new file. |
| `write` | Wrote it; shown alongside `read`/`probe`/`exec` for self-inflicted reruns, or alone if only written. | The build itself modifies the path (a self-inflicted rerun). | Rerunning after the command's own write, which is often the intended fix. |
| `unknown` | Kizz cannot determine the access kind because the record does not store one. | Anything another kind can mean. | Tracking whatever the command did with the path. |

#### Failures

Failures are held during the build and printed once at the end.
Each task still failing when the build finishes gets one failure block:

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

* The header shows the task name, `file:line`, the pass number (from pass 2 onward), and the failing step.
* `command:` shows the full command, `cwd:` its working directory, and `exit:` its exit code alongside the codes `expect` accepts.
  If a signal killed the command, `signal: SIGKILL` (with the signal name) replaces `exit:`.
* `looked for and did not find:` lists up to 5 missing paths the task probed
  (any of which may explain the failure), each in backticks indented by two spaces.
  If more than 5 paths were missing, it collapses to `looked for and did not find: N paths`; if none, the section is omitted.
* Each line printed by the task program in its latest run appears prefixed with `print:`.
* Captured command output appears under `output:` (for `capture = "merged"`) or under `stdout:` and `stderr:`
  (for `capture = "split"`, the default); an empty stream displays `none`.
  Streams longer than 40 lines show the last 40 under `… last 40 of N lines; full output: kizz why <file:line>`,
  or end with `the full output was not stored` if no stored record exists.
* `error:` shows the Starlark error, followed by the indented source location and Starlark stack trace.
* Failures outside a command (such as a bare program name without `PATH`, an invalid pattern, `fail()`, or a script error) omit
  `command:`, `cwd:`, `exit:`, and output lines.
  A missing or non-executable program shows only the `command:` line.
* Under `--fail-unchecked`, the block lists each unchecked command with its `command:`, `cwd:`, exit marked `(unchecked)`,
  and captured output, followed by the `error:` naming `--fail-unchecked`.

DNS lookups themselves are not denied for being lookups: kizz answers them
(`REFUSED` under `network = False`, as described in [DNS lookups](@/reference/starlark.md#dns-lookups));
only fail-closed safety checks and policy limits can deny a port-53 call.
When kizz denies a network call under [`network = False`](@/reference/starlark.md#network) or outside a step's `network` allow-list,
both the step and task lines show status `denied`, and the failure block ends with the denial, the step's network rules,
and the `run()` source location:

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

* The denial reports the syscall (`connect` or a send), protocol
  (`TCP` or `UDP`, when known), address and port, and the program with its PID.
  If DNS lookups during the command resolved to that address, those hostnames appear in parentheses,
  e.g. `connect to TCP 140.82.112.3:22 (github.com)`.
  Fail-closed denials show `an unknown destination`, may omit the program name, and give the specific reason: `non-native call (…)`,
  `destination not read (…)`, `unspecified address family`, or `socket not inspected (…)` instead of `not allowed`
  (see [denials](@/reference/execute-report.md#denials)).
  If another thread changed a redirected port-53 destination mid-call,
  the reason is `redirected destination changed during the call`.
  If a `connect` reached a different peer than the allowed destination,
  both are shown—such as `connect to TCP 192.0.2.1:443 (reached 192.0.2.9:443)`—with the reason `peer not the allowed destination`.
  Because kizz kills the command's process tree immediately, the block has no `exit:` line and no output.
* Unlike ordinary failures, a network denial halts the entire build immediately: running steps are cancelled,
  no further steps or passes start, and the denied run is not recorded, so the next build runs the step again.
* Standard error prints `the build stopped at a denied network call: it started nothing new, and the denied run was not recorded`.
  Under `--json`, the `step` and `task` records carry status `denied`, and the `failure` record's message is the denial.
* The step's network rules are printed in normalized `PROTO:HOST:PORT` form
  (for example, `the step's network rules: network=["TCP:example.com:443", "ANY:[2001:db8::1]:443"]`)
  or `network=False`, showing the rules themselves rather than resolved IP addresses.

If a step's `network` allow-list contains a hostname that no resolver can resolve, the step fails before starting its command.
This is treated as an ordinary failure rather than a denial, so the build continues running other tasks.
The error notes that the command did not start, lists each unresolvable hostname with each resolver's response,
and lists all queried resolvers (the system resolver plus any from [`--dns-server`](@/reference/command-line.md#dns-server)).

A build that fails to settle stops under one of two rules, named on its first line
(where "unsettled tasks" are the tasks that do work in the next pass):

* **Early stop**: if pass `K` (`K >= 3`) does work in the exact same set of tasks as pass `K-1`,
  kizz stops with `the build did not settle: pass K left the same tasks unsettled as pass K-1`.
* **Pass limit**: if pass `N` (the [`--max-passes`](@/reference/command-line.md#max-passes) limit) still does work,
  kizz stops with `the build did not settle: it reached the limit of N passes (--max-passes), and pass N` followed by what
  that pass did.

If both conditions trigger on the same pass, the early stop is reported.
Beneath that line, kizz prints the inputs that kept changing and who wrote them, the files task programs kept modifying,
or the tasks that kept running commands.

#### Warnings

Warnings are also held during the build and printed once on standard output after failure blocks and before the final line.
First, build-wide warnings (not tied to a single task) are printed in full as `warning: <message>`—such as discovery warnings
(for example, a block with neither tags nor a name),
a tag matching no tasks, or [`.kizz.json`](@/reference/kizz-json.md#reading) issues
(an ignored file or section, or a file that could not be saved).
Next, each warning category that occurred is summarized on one line in this order:

```text
warning: <N> <kind text>; first: <file:line>; details: kizz why <file:line>
```

| Kind text | Warnings of the kind |
| --- | --- |
| `unchecked non-zero exit(s) (--fail-unchecked fails it/them)` | Each unchecked exit in the final settled results: task, command, how it ended, and whether it came from cache. |
| `step(s) with DNS lookups refused` | Each `network = False` command whose DNS queries kizz answered with `REFUSED` (without stopping the build): command, distinct hostname count, cache status, each refused name (with query count when > 1), and any overflow count past 1024 names. Unlisted names refused under an allow-list do not emit a build warning; inspect them with `kizz why`. |
| `self-inflicted rerun(s)` | Each step that reran in consecutive builds for a reason it caused itself: step, command, and reason ending with `:`, followed by each input indented by two spaces. |
| `command(s) traced incompletely` | Each incompletely traced command with the reason; its result is not cached. |
| `file(s) changed by something else during a run` | Each command where an external process modified a file after the command read it; its result is not cached. The reason and file count end with `:`, followed by each file indented by two spaces. |
| `system call(s) the tracer does not know (cached only with --cache-unknown-syscalls)` | Each command that invoked unknown system calls, listing the syscall numbers and whether the result was cached. |
| `fetch warning(s)` | Each stored copy used under the `"warn"` failure policy, plus other fetch and remote-module notices: unverified offline destinations, mirror files overwritten after local edits, mismatched vendored files, and fragment options falling back to built-in defaults. |
| `remote module(s) that changed` | Each remote module whose content changed since the previous build, with its URL and revisions. |

* `N` counts occurrences (at most once per step per build), using singular wording when `N` is 1.
* `first:` gives the `file:line` of the first task with that warning, and `kizz why <file:line>` inspects it.
* With `--verbose`, every warning in each category is printed in full under its summary line, indented by two spaces.
* Warnings are not repeated after the build.

For example, two tasks leaving non-zero exits unchecked:

```text
warning: 2 unchecked non-zero exits (--fail-unchecked fails them); first: kizz.md:3; details: kizz why kizz.md:3
build succeeded: 2 tasks, 0 failed, 2 ran, 0 cached  0.1s
```

On Ctrl-C, kizz stops starting new work and sends `SIGINT` once to the running command.
Build commands start with the default `SIGINT` handler even if kizz inherited `SIGINT` ignored
(for example, as a background job in a shell without job control), ensuring the interrupt reaches them.
For a traced command, kizz kills any remaining processes 2 seconds later and does not cache the result.
For an untraced step, the interrupt and kill target its original process group and direct child;
descendants that leave that process group cannot be tracked or killed by kizz.
Output draining stops immediately on cancellation so inherited pipes cannot hang exit.
Kizz then closes its clone, merges it into the cache
(step 7 [above](#kizz-build)), releases and deletes the lock file, and exits with status 130.

### Exit statuses

* 0 when the build succeeds (including when a tag matches no tasks).
* 1 when a task fails in the final pass, when kizz denies a command's network call, or when the build does not settle.
* 2 when no tag is given, or for an invalid tag, invalid `--output`, configuration error, `--parallel`, or an unusable cache
  (cannot be located, locked, opened, or belongs to another machine or user).
  Internal kizz errors (such as failing to spawn a thread) and stack overflows
  (for example, deeply nested values in a task program, after releasing the lock file) also exit with status 2.
  If writing the `--output` records file fails, an otherwise successful build exits with status 2.
* 130 when Ctrl-C interrupts the build.

### Examples

The first build runs the command in the task tagged `ci`, whose program writes `out/count.txt`.
A confirming second pass checks the task again, runs nothing, and prints nothing:

```sh
kizz build ci
```

```text
count  kizz.md:5  new  OK  0.1s
  step 1  wc -w notes.txt  OK  0.1s
build succeeded: 1 task, 0 failed, 1 ran, 0 cached  0.2s
```

The next build finds nothing changed and summarizes the cached task:

```sh
kizz build ci
```

```text
ok: 1 task unchanged  0.0s
build succeeded: 1 task, 0 failed, 0 ran, 1 cached  0.0s
```

With `--verbose`, the cached task prints its own line instead of the summary count:

```sh
kizz --verbose build ci
```

```text
count  kizz.md:5  unchanged  OK  0.0s
build succeeded: 1 task, 0 failed, 0 ran, 1 cached  0.0s
```

After changing `notes.txt` to `one two three four`, `--explain` prints the full reason under the step and narrates pass 2:

```sh
kizz build --explain ci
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

In another directory, a task whose command exits with a code rejected by `expect` fails the build with status 1.
Here `kizz.md` has the heading "Check the config" on line 3, `env.inherit("PATH")`,
and `run("cat", "config.txt", expect = [0])` on line 7 while `config.txt` does not exist:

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

Omitting tags or passing `--parallel` exits with status 2:

```sh
kizz build
```

```text
error: no target given; give one target, or several joined with `+`; the available targets are: ci
```

```sh
kizz build --parallel ci
```

```text
error: parallel execution is not implemented yet; `kizz build` runs one task at a time with --sequential, the default
```

## `kizz why`

Prints the reasons recorded by the most recent build for every command in tasks under a path, along with how each command ended,
its output, and what each task fetched.

```text
kizz why [--cached=<true|false>] [--inline-shell-reasons] [<path> | <kizz.md>:<line>]
```

`kizz why` does not run any tasks.
It reads the cache under the cache lock, waiting only while another command holds the lock (and printing what it is waiting for).
It reads only merged cache state: results from an in-progress build or run appear
once its [merge](#the-clone-and-the-merge) completes.

### `--cached`

`--cached=false` shows tasks that had at least one command execute.
`--cached=true` shows tasks that had at least one command, all served from the cache.
Each matching task includes all of its steps.
Omit the flag to show every task, including tasks without commands (such as a task that only fetches).
Filtering considers commands only: fetches are displayed alongside their task but do not count as commands.
This filter also applies when selecting a task by `<kizz.md>:<line>`.

### `--inline-shell-reasons`

Replaces the standard report with a list of every step in the selected tasks whose `run()` call provided an
[`inline_shell_reason`](@/reference/starlark.md#inline-shell-reason), making those justifications easy to audit.
Task selection works the same way as the standard report
(most recent build under a path, or a specific `TARGET`, filtered by `--cached`).

* The first line gives the count: `In the most recent build under`, the path, and the number of matching steps.
* Each step prints one header line with its task
  (`kizz.md:<line> (<heading>)`),
  task name, step number, and command, followed by an indented `reason:` line containing the stored text.
  Steps are sorted by `kizz.md` path, task line number, and step number.
* If no step provided a reason, it prints `No step of the most recent build under`, the path, and `gave an inline shell reason.`,
  then exits with status 0.

Only tasks previously executed by `kizz build` or `kizz run` are listed, because a reason is recorded only when `run()` executes.

```sh
kizz why --inline-shell-reasons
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

Prints the help for `kizz why` and exits with status 0.

### Output

* A header line: `The most recent build ran`, the matching task count, and the path (with `:<line>` for a single task).
* Each task with its tags, marked `(failed)` if it failed or `no commands ran` if it did not run any commands.
* For each step: its command, any [`inline_shell_reason`](@/reference/starlark.md#inline-shell-reason) as `inline shell reason:`,
  and how it ended—`exit:` with its exit code, `signal:` with the killing signal
  (e.g. `signal: SIGKILL`), or `exit: none` with why it failed to start.
  Both the outcome and output come from the stored record, so cached steps show the original run's results.
* Step timing metadata on one line after the outcome: if the step has been restored from cache, `cached;`, the hit count,
  and `last restored at <timestamp>`, followed by total run count, last run timestamp and duration, cumulative duration,
  and average duration—for example,
  `cached; 37 hits, last restored at 1765707360.500000000; ran 4 times, last at 1765707300.000000000 taking 14.0s, 56.0s in total, 14.0s on average`.
  Steps with zero cache hits omit the hit count and restore timestamp.
  Timestamps are seconds since the Unix epoch with nine decimal places, and durations use the same format as build lines.
* Why the step ran or was cached, untracked `/proc` and `/sys` accesses, and network connections.
  IPv4 and IPv6 connections whose address came from a DNS lookup during the command are annotated with the hostname,
  e.g. `140.82.112.3:443 (github.com)`.
  Unix socket paths resolved for a [`sockets`](@/reference/starlark.md#sockets) pattern list show both paths,
  e.g. `Unix socket /tmp/link.sock (resolved to /run/s.sock)`.
* Unix sockets refused by the step's [`sockets`](@/reference/starlark.md#sockets) policy appear under `sockets refused:`,
  sorted one per line, each with the hint `add it to sockets = [...] if the command needs it`
  (or naming the resolved path, such as ``add `/run/s.sock` to sockets = [...] if the command needs it``).
  Because these are stored in the step record, cached steps show them too.
  Up to 1024 distinct sockets are recorded per command; extras are summarized on a trailing line
  (e.g., `+3 more sockets refused past the first 1024`).
  Refused sockets are purely diagnostic and never affect step keys or cache checks.
* Intercepted DNS queries appear after connections and refused sockets: `names looked up: none`,
  or one line per hostname showing returned addresses, `no address`, or `refused` with the reason
  (`unlisted`, `network=False`, or `not an allowed DNS server`),
  plus `(N lookups)` when queried more than once—for example, `example.com: refused, unlisted (3 lookups)`.
  Up to 1024 distinct names are recorded per command; additional queries are summarized on a trailing line
  (e.g., `+12 more lookups of names past the first 1024`).
  DNS lookups are purely diagnostic and never affect step keys or cache checks.
* Unknown system calls invoked by the step, if any.
* Recorded machine state for each part named by the step (or every part with `--verbose`).
* Count of accesses excluded by the step's `ignore` patterns, plus accesses to `.kizz.json` in the working directory
  (which are [never a dependency](@/reference/kizz-json.md#never-a-dependency)).
* Stored output: when selecting a task by `<kizz.md>:<line>` or passing `--verbose`,
  the full output is printed indented under `stdout:` / `stderr:` (for `capture="split"`) or `output:`
  (for `capture="merged"`), with `none` for empty streams.
  Otherwise, a single summary line shows line counts (e.g., `stdout: 1 line, stderr: 0 lines` or `output: 60 lines`).
  Commands with `interactive = True` used the terminal directly,
  so they display `output: none stored, the command was interactive and had the terminal`.
  Commands in a task marked `interactive` show the reason `the task is interactive, so the command is untraced and runs every time`
  and have no observed accesses.
* If a step's record is no longer in the cache, kizz notes that instead of showing its command, outcome, and output.
* After the steps, every fetch made by the task
  (including remote modules)
  is listed in execution order: kind, canonical URL, cache decision
  (checked and changed, checked and unchanged, fresh by `ttl` with age, reused from this build, read at the loading module's commit,
  immutable, offline, or reused after a failed check with the error), before/after revisions, `stale` if unverified, and file counts
  (written, removed, adopted) for files and trees.
  Fetches reused silently under `on_failure="reuse"` still display their underlying error here.
  URLs never include passwords, and header values are omitted.
* A warning for each step that reran in consecutive builds for a reason it caused itself.

If no build has recorded tasks under the path, kizz prints `No build has recorded a task under` followed by the path.
If a build exists but `--cached` matches nothing, it reports that separately.

### Exit statuses

* 0 when the report is printed (including when nothing matches).
* 2 if `<kizz.md>:<line>` has a non-numeric line or does not match a recorded task in that file.
* 2 if the cache cannot be located, locked, opened, or read.

### Examples

After running the examples in [`kizz build`](#kizz-build):

```sh
kizz why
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

Because the task opens on line 5 of `kizz.md`, `kizz.md:5` selects it alone and prints its full output:

```sh
kizz why kizz.md:5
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
kizz why kizz.md:6
```

```text
error: no recorded task of `kizz.md` opens on line 6; its recorded tasks open on line 5
```

This exits with status 2.

```sh
kizz why sub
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

Prints the help for `kizz list` and exits with status 0.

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

Subcommands for managing the shared cache: [`kizz cache clean`](#kizz-cache-clean), [`kizz cache reset`](#kizz-cache-reset),
and [`kizz cache optimize`](#kizz-cache-optimize).

```text
kizz cache clean
kizz cache reset ...
kizz cache optimize
```

`kizz cache clean` and `kizz cache reset` wait until no build or run is active before taking the cache lock,
so neither runs concurrently with a build.
`kizz cache optimize` takes only the cache lock and can run safely while builds are active.
All three wait if needed and print what they are waiting for.
`kizz cache clean` and `kizz cache reset` discard leftover clones from crashed builds and runs without merging them
(printing `deleted N orphaned clones of the cache without merging`) and compact the database when finished.
These commands modify only cache entries—never project files—with one exception:
`kizz cache reset --remove-mirrors` deletes the mirrored files whose records it removes.
Running `kizz cache` without a subcommand is a command-line error (exit status 2).
See [Caching](@/guide/caching.md) for what the cache stores.
None of these commands read, write, or delete [`.kizz.json`](@/reference/kizz-json.md).

### `-h`, `--help`

Prints the three subcommands and exits with status 0.

## `kizz cache clean`

Removes cache entries for files and dependencies that no longer exist, without prompting.

```text
kizz cache clean
```

* Checks every recorded path.
* Removes any step record that depended on a file that existed when recorded and no longer exists.
* Removes task records, step positions, and learned-order entries for `kizz.md` files that no longer exist.
* Removes last-writer entries for paths that no longer exist.
  (Writes to character or block devices such as `/dev/tty` do not create last-writer entries.)
* Strips deleted `kizz.md` tasks from the owner lists of kept step records.
* Preserves dependencies on paths that did not exist when recorded, because those missing-file dependencies are still valid.
* Cleans the fetch store by removing unreferenced fetched content, leftover temporary files,
  and destination records for mirror directories that no longer exist.
  Source records, their referenced content, and cached git repositories
  (shared across builds by URL) are kept; only `kizz cache reset --all` removes them.
  Never modifies project files.

Takes no options or arguments other than `--help`.

### `-h`, `--help`

Prints the help for `kizz cache clean` and exits with status 0.

### Output

Prints how many recorded paths were checked and how many no longer exist, followed by removed counts per family
(or a message noting nothing was removed).

### Exit statuses

* 0 when cleaning finishes, whether or not anything was removed.
* 2 if the cache cannot be located, locked, opened, or cleaned.

### Examples

```sh
kizz cache clean
```

```text
checked 8 recorded paths; 0 no longer exist
nothing to remove: no cache entry is about a file that no longer exists
```

## `kizz cache reset`

Wipes all cache entries for tasks under a path—or the entire cache with `--all`—after previewing what will be removed and asking
for confirmation.

```text
kizz cache reset [--yes] [--remove-mirrors | --keep-mirrors] [<path>]
kizz cache reset --all [--yes] [--remove-mirrors | --keep-mirrors]
```

* A path reset removes step records, step positions, task records, and learned-order entries for tasks under the path,
  last-writer entries for paths under it, and destination records for mirrors at or under it.
  (Writes to devices such as `/dev/tty` or `/dev/null` do not create last-writer entries.)
  Step records shared with tasks outside the path are kept, with only the reset tasks removed as owners.
  Source records and fetched content are kept because builds share them by URL.
* `--all` wipes the entire cache, even if it has a different schema version or belongs to another machine or user.
* Every reset first previews what it will remove: the task count and entry counts per family.
* It then prompts `Remove these entries? [y/N]` on standard error and reads standard input.
  `y` or `yes` (case-insensitive) proceeds; anything else aborts without removing entries.
* If standard input and standard error are not both terminals, kizz refuses to run without `--yes`.
* If there is nothing to remove, kizz reports that and exits without prompting.

If a reset would remove destination records for mirrors whose files still exist in the project, leaving them untracked,
kizz requires an explicit choice:

* Kizz lists each affected mirror: its directory, source, how many recorded files still match the fetched content,
  how many were modified locally (listed one per line under `changed since fetched:`),
  and how many fetch-created directories would become empty.
  Any invalid recorded path is listed under `rejected, never deleted:`.
* `--remove-mirrors` deletes those mirrored files and empty directories; `--keep-mirrors` leaves them in place untracked.
* On a terminal without either flag, kizz prompts `Remove these entries and leave the mirrored files in place, untracked? [y/N]`
  instead; anything other than yes aborts.
* With `--yes` or without a terminal, either `--remove-mirrors` or `--keep-mirrors` is required; omitting both exits with status 2.
* Mirrors whose files are already gone do not require a mirror flag, and passing one when no mirror files remain has no effect.
* Vendored directories and individually fetched files do not have destination records, so a reset never touches them.
* Recorded files beneath a symlink or any non-directory path count as gone.

### `PATH`

Directory whose task entries should be wiped, relative to the current directory (defaults to `.`).
Paths that no longer exist still match entries recorded under them.
Passing both a path and `--all` is an error (exit status 2).

### `--all`

Wipes the entire cache instead of entries under a path.
Before prompting, notes if the cache has a different schema version, belongs to another machine or user, or lacks a cache identity.
Off by default.

### `--yes`

Skips the confirmation prompt so the reset runs immediately, even without a terminal.
Off by default.

### `--remove-mirrors`

Also deletes files belonging to mirrors whose destination records are removed: specifically, every file listed in the record
(including locally modified ones) and any directory created by the fetch that becomes empty.
Files not written by a fetch—and any directories containing them—are left untouched.

* Every recorded path must be a valid mirror path
  (valid UTF-8, relative, no `.` or `..` components, no empty segments, and no NUL, newline, or backslash).
  If a destination record contains an invalid path, kizz refuses with status 2 before prompting, deleting files,
  or modifying the cache, and lists the mirror, source, and offending paths.
* Paths beneath a symlink or non-directory are never deleted, nor are fetch-created directories that are no longer real directories;
  kizz rechecks this right before each deletion.
* Mirrored files are deleted before cache entries are removed.
  If a deletion fails, kizz stops with status 2, reports the failing path and how many files/directories were already deleted,
  and leaves all cache entries intact so remaining files stay tracked.
* Combining `--remove-mirrors` with `--all` is refused
  (exit status 2)
  for a cache with a different schema version, foreign identity, or missing identity, because its paths belong to another machine
  (and no mirror option is needed for such a cache).

Mutually exclusive with `--keep-mirrors` (combining both exits with status 2).
Off by default.

### `--keep-mirrors`

Leaves mirrored files in place as untracked files when removing their destination records.
The next build that fetches into that mirror treats them as untracked: files matching upstream content are adopted,
modified files are overwritten, and files absent from upstream fail the task.
Off by default.

### `-h`, `--help`

Prints the help for `kizz cache reset` and exits with status 0.

### Output

* First, `kizz cache reset wipes every entry for the tasks under` and the path—or with `--all`,
  `kizz cache reset --all wipes the whole cache at` and the cache directory—followed by task and entry counts.
* If mirror files exist in the project, `the reset removes the destination record of` and the mirror count,
  a summary of each mirror and its locally modified files, and what `--remove-mirrors` or `--keep-mirrors` will do.
* With `--remove-mirrors`, `deleted`, the count of deleted files and directories, and the mirror count.
* Next, `removed` with entry counts per family
  (including destination records), or with `--all`, `wiped the whole cache: removed` and the counts.
* If the prompt is declined, prints `reset declined; nothing was removed` instead.

### Exit statuses

* 0 when the reset finishes, even if declined or if there was nothing to remove.
* 2 for a path combined with `--all`, a missing terminal without `--yes`, an unreadable prompt response,
  combining `--remove-mirrors` and `--keep-mirrors`, remaining mirror files without a mirror flag when prompting is unavailable,
  `--remove-mirrors` on an unreadable or foreign cache, `--remove-mirrors` on an invalid recorded mirror path,
  a mirror deletion failure, or an unusable cache (cannot be located, locked, opened, or modified).

### Examples

After the runs in [`kizz run`](#kizz-run),
`kizz cache reset --yes` printed a preview starting with
`` kizz cache reset wipes every entry for the tasks under `/tmp/ref/demo`: 2 tasks; 3 step records, `` followed by the line below.
Running it a second time found nothing to remove:

```text
removed 3 step records, 2 step positions, 2 task records, 0 learned-order entries, 1 last-writer entry
```

```text
the cache has no entries for tasks under `/tmp/ref/demo`; nothing to remove
```

Without a terminal and without `--yes`, a reset previews what it would remove and refuses with status 2:

```text
error: refusing to reset the cache without a terminal to ask for confirmation; pass --yes to reset without asking
```

## `kizz cache optimize`

Merges leftover results from crashed runs and compacts the cache database.

```text
kizz cache optimize
```

* Acquires the cache lock (waiting and reporting the holder if busy), but does not wait for active builds or runs:
  compacting the database is safe while they execute.
* First merges any leftover clones from crashed builds and runs into the cache and deletes them, just as the next build would.
* When no build or run is active and no leftover clones remain, also prunes tombstone records kept for merging live builds;
  while any clone exists, those tombstones are preserved.
* Compacts the entire database to reclaim space from deleted entries and improve read performance.
  Builds compact automatically from time to time; this command triggers compaction immediately.
* If the cache has no database or zero entries, there is nothing to optimize.

Takes no options or arguments other than `--help`.

### `-h`, `--help`

Prints the help for `kizz cache optimize` and exits with status 0.

### Output

Prints `cache optimized:`, table counts before and after, disk size before and after, and elapsed time.
Any crashed run clone that fails to merge or delete emits a notice on standard error.
For an empty cache, prints `the cache at`, the cache directory, and `is empty; nothing to optimize`.

### Exit statuses

* 0 when compaction finishes or when there is nothing to optimize.
* 2 if the cache cannot be located, locked, opened, or compacted (including caches rejected due to schema version or identity).

### Examples

```sh
kizz cache optimize
```

```text
cache optimized: 4 tables → 1, 16.1 MB → 15.8 MB, 0.21s
```

## `kizz execute`

Runs a program, traces its entire process tree, and writes an observation report of every path it touched.

```text
kizz execute --output=<file> [--compact] [--json] -- <program> [<arguments>...]
```

`kizz execute` does not require a `kizz.md` or a cache: it never opens the cache, never takes the cache lock,
and never creates a cache directory.
It never caches results, so every invocation runs the program.
It does not record build dependencies, so its report includes every path the program touched—including
[`.kizz.json`](@/reference/kizz-json.md#never-a-dependency) in the current directory.
See [Observing a command](@/guide/execute.md) for usage and how to read reports.

* The program and its arguments come after the required `--`, and the program runs directly without a shell.
* A program name containing `/` is treated as a file path (relative to the current directory unless absolute).
  A bare name without `/` is resolved using kizz's `PATH`, just as `run()` resolves commands in a task.
  Each path checked during lookup appears as an observation on the command's first program in the report.
  If `PATH` is unset in kizz's environment, a bare name is not found.
* The program inherits kizz's full environment and current directory unchanged.
* `kizz execute` does not enforce network rules.
  It allows and records all Unix sockets except `systemd-resolved` and `nscd`, which it always refuses softly
  (with no override) so glibc lookups go through intercepted DNS (see [soft refusals](@/reference/execute-report.md#soft-refusals)).
* The program inherits kizz's standard input, output, error, process group, and session, keeping access to the terminal.
  Kizz does not print a banner or write to standard output; it writes to standard error only on its own errors
  (such as failing to start the program, a tracer failure, or failing to write the report).
* Kizz waits for the entire process tree to exit before writing the report to `<file>`, so the program never sees the report file.
* The report is written regardless of outcome (normal exit, signal, failure to start, or tracer failure).
  If kizz itself is killed, traced processes die with it and no report is written.

Signal handling while the program runs:

* Kizz ignores `SIGINT` and `SIGQUIT` (like `time`), and the program gets their default handlers so Ctrl-C reaches it directly.
* Kizz forwards `SIGTERM` and `SIGHUP` to the program; a signal sent to the whole process group arrives twice.
* Any of those four signals that was already ignored when kizz started remains ignored for both kizz and the program.
* Ctrl-Z stops kizz along with the program, and `fg` resumes both.
  A traced process may continue briefly after Ctrl-Z until its next traced syscall or signal.

### `--output`

Destination file for the report (`--output=<file>` or `--output <file>`).
Required; there is no default.
Relative paths resolve against the current directory.
Before starting the program, kizz verifies that the path is not a directory and that its parent directory exists;
otherwise it exits with status 2 without running anything.
If `<file>` already exists (a regular file, symlink, FIFO, or `/dev/stdout`), kizz opens, truncates, and overwrites it in place
(following symlinks), preserving its inode, mode, owner, and hard links.
In-place writes are not atomic: concurrent readers may see a truncated or partial file, and hard links see the new content.
If `<file>` does not exist, kizz writes a new hidden file in the same directory and renames it into place.

### `--compact`

Writes a compact report that merges all process observations into a single flat set without listing individual processes.
By default, reports are hierarchical (grouped by process, program, and touched paths).

### `--json`

Writes the report as JSON instead of plain text.
Plain text is the default.
See [The kizz execute report](@/reference/execute-report.md) for both formats and all JSON fields.

### `PROGRAM`

The program and its arguments, passed after `--`.
Tokens after `--` that look like flags (such as `-j8`) are passed to the program.
Required: omitting `--` or passing nothing after it exits with status 2.
Arguments do not need to be valid UTF-8.

### `-h`, `--help`

Prints the help for `kizz execute` and exits with status 0.

### Exit statuses

* The program's exit code, or `128 + signal` if killed by a signal (such as 143 for `SIGTERM`).
* 127 if the program is not found.
* 126 if the program is found but cannot be executed or started.
* 125 if kizz itself fails after parsing arguments (tracer failure, report write failure, or stack overflow).
* 2 for a command-line error (such as a missing `--output` or missing parent directory); nothing runs.

### Examples

```sh
PATH=/usr/bin kizz execute --output=report.txt -- wc -w notes.txt
```

`wc` prints `4 notes.txt` to the terminal as usual, kizz exits with status 0, and `report.txt` contains:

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

A missing program exits with status 127, prints this error, and still writes a report:

```sh
PATH=/usr/bin kizz execute --output=report.txt -- no-such-tool
```

```text
error: program `no-such-tool` was not found in PATH
```

Command-line errors exit with status 2 without running anything:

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

Runs one runnable task by name, once, streaming each command and its output live—or, with `--quiet`,
printing compact build-style output.

```text
kizz run [--no-cache] [--quiet] [--explain] [--fail-unchecked] [--cache-unknown-syscalls] [--offline]
         [--dns-server=<spec>]... [--output=<file>] [--compact] [--json] <name> [-- <arguments>...]
```

1. Validates `--output`, `--compact`, and `--json`, then briefly acquires the cache lock to create a private cache clone
   (waiting if another process holds the lock, just like `kizz build`).
2. Opens its clone and discovers every `kizz.md` under the current directory; any configuration error exits with status 2.
3. Selects the task named `<name>` from the `kizz.md` closest to the current directory (fewest directory levels down).
   If multiple tasks share `<name>` at that depth, kizz exits with an error listing their paths; if none matches,
   it lists available task names under the current directory.
4. Runs the task's program once using the cache, passing any arguments in `task.args`.
   No other task runs and no second pass occurs, even if the program modifies files.
   Under `kizz run`, `task.selected` is an empty list.
5. Prints any unchecked exits, the outcome, and a summary; writes the observation report if `--output` was passed;
   and [merges its clone](#the-clone-and-the-merge) back into the cache.

A command's `stdin` comes from `run()` or `/dev/null` as in a build,
except for `interactive = True` commands inside an `interactive` task, which inherit the terminal
(see [Interactive tasks](@/reference/command-line.md#interactive-tasks)).
`kizz run` never reads or writes [`.kizz.json`](@/reference/kizz-json.md) and has no preload options.
As in a build, `.kizz.json` in the current directory is never a dependency:
accesses to it are ignored and counted with ignored accesses, and directory listings of the current directory omit it.

### `NAME`

Required task name from the block's opening fence, such as `greet` for `starlark greet runnable`.
See [Running one task](@/guide/run.md) for how names are resolved.

### `ARGUMENTS`

Optional task arguments passed after `--`, exposed to the task program as `task.args` (a list of strings, empty by default).
Tokens after `--` that look like flags (such as `--fix`) are passed to the task.
Passing extra words after the task name without `--`, or passing non-UTF-8 arguments, exits with status 2.
Arguments are not included in the task program's hash; they affect caching only through how the program uses them.
You can forward them to a command with `run("cargo", "test", task.args)` because `run()` flattens lists in place
(keeping each element as one argument and adding nothing if `task.args` is empty).

### `--no-cache`

Forces every command in the task to run (as if each had `always = True`), while still recording results in the cache.
By default, commands whose recorded inputs have not changed replay from the cache.
No flag forces caching: commands with `always = True` or tasks with `cache=never` always run.

### `--quiet`

Switches output from live streaming to [`kizz build`](@/reference/command-line.md#output-of-a-build) format.
Off by default.

* Command output is neither streamed live nor replayed from cache.
* When the run finishes, kizz prints the task line and executed step lines
  (or `ok: 1 task unchanged` if every step was cached),
  any failure block, warning summary lines, and the final line
  (`run succeeded`, `run failed`, or `run interrupted`, followed by `1 task, F failed, R ran, C cached` and duration).
* With `--no-cache`, the task and its steps show status `always`.
* With `--verbose`, adds the same extra output as in a build: each step's `started` line, captured output, and task `print()` lines.
* `print(..., debug=True)` still writes to standard error immediately.
* On a terminal, shows the build-style live status line while a command runs.

`--quiet` must appear after `run`; placing `--quiet` after `--` passes it as a task argument.
`--output`, `--compact`, and `--json` still control the observation report.
Exit statuses are unchanged.

Passing `--quiet` for an `interactive` task exits with status 2,
because interactive commands use the terminal directly and cannot have their output suppressed.
The error names the option and task (e.g., ``--quiet cannot run the interactive task `talk`: …``).
This check runs after task selection and before the terminal check; nothing in the task executes and the lock file is removed.

### `--explain`

Prints the full rerun or cache reasons under each command line
(instead of a one-line summary),
matching `kizz build`, and prints every fetch made by the task
(including remote modules and unchanged fetches) with its cache decision after the run ends.
Off by default.

### `--fail-unchecked`

Fails the task if its program leaves a non-zero exit code or signal unchecked, matching `kizz build`.
By default, unchecked exits produce a warning after the run.

### `--cache-unknown-syscalls`

Caches results for commands that invoked unknown system calls, matching `kizz build`.
By default, such results are not cached.

### `--offline`

Prevents kizz's own fetches from contacting upstream servers and uses only the cache's fetch store,
matching [`kizz build`](@/reference/command-line.md#offline).
Does not affect network access for the task's commands.
Off by default.

### `--dns-server`

Adds extra DNS servers alongside the system resolver for kizz's own hostname lookups,
matching [`kizz build`](@/reference/command-line.md#dns-server): repeatable, comma-separated, with the same spec syntax.
Values combine with [`KIZZ_DNS_SERVERS`](@/reference/environment.md#kizz-dns-servers) and the system resolver;
none replaces the others.
An invalid spec in either source exits with status 2 before anything runs, quoting the spec and naming its source.
These servers are never added to a command's allow-list,
though they are allowed DNS servers just as in [`kizz build`](@/reference/command-line.md#dns-server).

### `--output`

Writes an observation report of the run's commands to `<file>` when the run finishes (`--output=<file>` or `--output <file>`).
By default, no report is written.

* Uses the same format as `kizz execute` (see [The kizz execute report](@/reference/execute-report.md)).
* Each executed command is the root of its own process tree, in execution order.
* Cache hits appear as cached entries without observations; pass `--no-cache` to observe every command.
* The task program's own file accesses (such as `fs.write`) appear in a dedicated entry.
* Fetches (including remote modules) are listed after the task program with their cache decisions
  (see [fetches](@/reference/execute-report.md#fetches)).
* Relative paths resolve against the current directory.
  If `<file>` is a directory or its parent directory does not exist, kizz exits with status 2 before taking the cache lock.
* Written whether the run succeeds, fails, or is interrupted,
  overwriting an existing file in place or creating a new file via atomic rename
  (see `--output` under [`kizz execute`](#kizz-execute)).
  Not written if the task could not be launched at all (for example, an unknown task name).
* If writing the report fails, an otherwise successful run exits with status 2; any other exit status is preserved.
* Passing `--output` for an `interactive` task exits with status 2,
  because all commands in an interactive task run untraced and produce no observations.
  The error names the option and task (e.g., ``--output cannot run the interactive task `talk`: …``).
  Checked after `--quiet` and before the terminal check; nothing runs, no report is written, and the lock file is removed.

Kizz requests full process-tree tracking from the tracer only when `--output` is passed.

### `--compact`

Writes a compact report combining observations from all processes into a single set.
Requires `--output`.
Off by default (hierarchical report).

### `--json`

Writes the observation report as JSON instead of plain text.
Requires `--output`.
Off by default (plain text).
Passing `--compact` or `--json` without `--output` exits with status 2.

### `-h`, `--help`

Prints the help for `kizz run` and exits with status 0.

### Interactive tasks

A task marked [`interactive`](@/reference/kizz-md.md#interactive) runs only under `kizz run`.
Every command in an interactive task runs untraced every time,
showing the reason `the task is interactive, so the command is untraced and runs every time`
and counting toward executed commands in the summary.
A command called with [`interactive = True`](@/reference/starlark.md#interactive) inherits the terminal for standard input, output,
and error; kizz does not capture or print its output.

* `--quiet` and `--output` both exit with status 2 for interactive tasks (see their entries above).
* **Terminal check**: before running the task program, kizz verifies that its own standard input is a terminal.
  If standard input is closed, `/dev/null`, a pipe, or a file, the task fails immediately with status 1 without storing anything:
  ``the task `talk` is interactive and needs a terminal, but kizz's standard input is not a terminal``.
  This check applies to any `interactive` task, even if the program would not reach an `interactive = True` command.
  Standard output and standard error may still be redirected; the interactive command inherits them from kizz.
* The command stays in kizz's process group (the terminal's foreground group when kizz runs in the foreground).
* Signal handling during an `interactive = True` command matches [`kizz execute`](@/reference/command-line.md#kizz-execute):
    * Ctrl-C and `SIGQUIT` go directly to the command; kizz ignores them and continues the run.
    * `SIGTERM` and `SIGHUP` sent to kizz are forwarded to the command once; when the command finishes, kizz starts nothing new,
      releases the lock, and exits with status 130.
    * Signals already ignored when kizz started remain ignored and are not forwarded.
    * Ctrl-Z stops kizz together with the command.
* If Ctrl-C kills the command, its result has `rc = None` and `signal = 2`;
  `expect` fails the task with status 1 rather than interrupting the run.
* Outside an `interactive = True` command
  (even within an `interactive` task),
  normal signal handling applies: Ctrl-C interrupts the run with status 130, and `SIGTERM`, `SIGHUP`,
  and `SIGQUIT` keep their default actions.
* [`kizz why`](@/reference/command-line.md#kizz-why) displays each command with that reason and its outcome,
  plus `output: none stored, the command was interactive and had the terminal` for `interactive = True` commands.
* Calling [`run(..., interactive = True)`](@/reference/starlark.md#interactive) in a task not marked `interactive` fails the task
  with status 1 (in both `kizz run` and `kizz build`) without executing the command.

Example interactive task:

````markdown
## Talk

```starlark talk runnable interactive
env.inherit("PATH")
run("sh", "-c", 'printf "name? "; read n; echo "hello, $n"', interactive = True, expect = [0],
    inline_shell_reason = "an example prompt, which no installed program provides")
```
````

```sh
kizz run talk
```

```text
run `sh -c printf "name? "; read n; echo "hello, $n"` (step 1): the task is interactive, so the command is untraced and runs every time
name? kizz
hello, kizz
run succeeded: kizz.md:3 (Talk); 1 command ran, 0 cached
```

Without a terminal:

```sh
kizz run talk < /dev/null
```

```text
error: kizz.md:3 (Talk) failed:
  the task `talk` is interactive and needs a terminal, but kizz's standard input is not a terminal
failed: kizz.md:3 (Talk)
  it looked for no path that is missing
run failed: kizz.md:3 (Talk); 0 commands ran, 0 cached
```

### Output

With [`--quiet`](@/reference/command-line.md#kizz-run), `kizz run` prints build-style output as described under `--quiet`.
Otherwise:

* Before each executed command, prints `run`, the command in backticks, its step number, and a one-line reason,
  then streams its output live (as if every `run()` had `stream = True`).
* For each cache hit, prints `cached`, the command, and its step number, then replays its stored output.
* No line is printed when `run()` fails before recording a step or invoking the tracer
  (such as a bare program name without `PATH`, an invalid `ignore` or `track` pattern, a `~/` pattern without `HOME`,
  or an unreadable cache); such calls are not counted as ran or cached in the summary.
* Missing or non-executable programs, commands that fail to start
  (such as a missing `cwd`), and tracer failures print a `run` line and count as commands that ran.
* With `capture = "split"` (default), stdout goes to standard output and stderr goes to standard error; with `capture = "merged"`,
  the combined stream goes to standard output.
* Unlike `kizz build`, `kizz run` does not buffer output: task `print()` lines, errors on standard error,
  and warnings on standard error appear immediately (with unchecked-exit warnings printed after the run).
* When the run finishes, prints `fetched`, the fetch kind, URL, task,
  and changed file count for every `fetch()` that wrote or removed files.
* Prints a summary line: `run succeeded`, `run failed`, or `run interrupted`,
  followed by the task and counts of executed and cached commands.
* Repeats all warnings in a summary on standard error at the end.

On Ctrl-C, the run stops just like a build: nothing new starts, the running command receives `SIGINT` once,
its result is not cached, and kizz exits with status 130.
During an `interactive = True` command, Ctrl-C goes to that command instead
(see [Interactive tasks](@/reference/command-line.md#interactive-tasks)).

When kizz denies a network call under [`network = False`](@/reference/starlark.md#network) or outside a step's allow-list,
the run stops immediately: kizz kills the process tree, starts nothing new, does not store a record,
prints the failure with the denial and network rules immediately,
and prints `the run stopped at a denied network call: it started nothing new, and the denied run was not recorded` on standard
error.
The summary line reports `run failed`, and kizz exits with status 1:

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
* 1 when the task fails, including when kizz denies a command's network call or an `interactive` task fails the terminal check.
* 2 for a command-line or configuration error, an unknown or ambiguous task name, an unusable cache,
  `--quiet` or `--output` on an `interactive` task, a report write failure after a successful run, or a kizz stack overflow
  (for example, deeply nested values in a task program).
* 130 when Ctrl-C interrupts the run, or when `SIGTERM` or `SIGHUP` is forwarded to an `interactive = True` command.

### Examples

```sh
kizz run greet
```

```text
run `echo hello, world` (step 1): never run: there is no record for this step
hello, world
run succeeded: kizz.md:13 (Greet); 1 command ran, 0 cached
```

Running it again serves the command from the cache and replays its stored output:

```text
cached `echo hello, world` (step 1)
hello, world
run succeeded: kizz.md:13 (Greet); 0 commands ran, 1 cached
```

Passing an argument with `--explain`, and then forcing a rerun with `--no-cache`:

```sh
kizz run --explain greet -- kizz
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
kizz run --no-cache greet -- kizz
```

```text
run `echo hello, kizz` (step 1): `kizz run --no-cache` was given
hello, kizz
run succeeded: kizz.md:13 (Greet); 1 command ran, 0 cached
```

With `--quiet`, output matches `kizz build` and command output is suppressed:

```sh
kizz run --quiet --no-cache greet -- kizz
```

```text
greet  kizz.md:13  always  OK  0.0s
  step 1  echo hello, kizz  OK
run succeeded: 1 task, 0 failed, 1 ran, 0 cached  0.1s
```

Running again with `--quiet` hits the cache and replays nothing:

```text
ok: 1 task unchanged  0.0s
run succeeded: 1 task, 0 failed, 0 ran, 1 cached  0.0s
```

Writing an observation report for the `count` task (whose program writes a file with `fs.write`):

```sh
PATH=/usr/bin kizz run --no-cache --output=run.txt count
```

```text
run `wc -w notes.txt` (step 1): `kizz run --no-cache` was given
4 notes.txt
run succeeded: kizz.md:5 (Count the words); 1 command ran, 0 cached
```

`run.txt` contains:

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

Errors that exit with status 2:

```sh
kizz run nope
```

```text
error: no task named `nope` under `.`; the task names under `.` are: count, greet
```

```sh
kizz run greet extra
```

```text
Error: expected `ARGUMENTS` to be on the right side of `--`
```

```sh
kizz run --json greet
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

Prints the help for `kizz completions` and exits with status 0.

## `kizz skill`

Prints the agent skill for kizz—a concise guide for AI agents writing `kizz.md` and working with kizz
(also shown on the [Agent skill](@/skill/_index.md) page).

```text
kizz skill [--install=<dir> [--force]]
```

`kizz skill` does not require a `kizz.md` or a cache: it never opens the cache and never prints the startup banner.
The output starts with frontmatter and includes the version of the `kizz` binary that generated it.
For a frozen or customized copy, redirect the output to a file and edit it (e.g., `kizz skill > path/SKILL.md`).

### `--install`

Target skills directory (`--install=<dir>` or `--install <dir>`).
Relative paths resolve against the current directory.
Kizz writes a stub skill to `<dir>/kizz/SKILL.md`, creating `<dir>` and `<dir>/kizz` if missing.
The stub shares the same frontmatter as the full skill and instructs the agent to run `kizz skill` and follow its output,
so it never goes stale.

* If the target file already matches the stub byte for byte, kizz leaves it untouched and writes nothing.
* Any other existing file or path at that location is rejected with status 2 unless `--force` is passed.
  A target that `--force` cannot overwrite (such as a directory) still fails with status 2.
* Writes follow the same rules as [`--output` in `kizz execute`](#kizz-execute): existing files are overwritten in place
  (following symlinks), and new files are created via a hidden file renamed into place.

### `--force`

Overwrites an existing `<dir>/kizz/SKILL.md` that is not the kizz skill stub.
Requires `--install` (passing `--force` alone exits with status 2).
Off by default.

### `-h`, `--help`

Prints the help for `kizz skill` and exits with status 0.

### Output

* Without `--install`: the full agent skill on standard output.
* After writing the stub: `wrote <dir>/kizz/SKILL.md`.
* When the file is already the stub: `<dir>/kizz/SKILL.md is already the kizz skill stub`.

### Exit statuses

* 0 when the skill is printed, the stub is written, or the stub is already up to date.
* 2 for `--force` without `--install`, an existing non-stub file without `--force`, or any directory/file I/O error.

### Examples

```sh
kizz skill --install .agents/skills
```

```text
wrote .agents/skills/kizz/SKILL.md
```

Running it again detects the existing stub and writes nothing:

```text
.agents/skills/kizz/SKILL.md is already the kizz skill stub
```

If `.agents/skills/kizz/SKILL.md` contains a custom skill, kizz refuses with status 2:

```text
error: .agents/skills/kizz/SKILL.md exists and is not the kizz skill stub; pass --force to overwrite it
```

## `kizz graph`

Planned: `kizz graph` will display the learned task graph showing producer-consumer order between tasks.
Currently the command is parsed but not implemented: it prints a scaffold notice and exits with status 2.
Takes no options or arguments other than `--help`.
See [Planned features](@/guide/planned.md).

```sh
kizz graph
```

```text
command scaffolded: graph
Show the learned task graph.
target: <none>
This command is parsed but not wired to behavior yet.
```

### `-h`, `--help`

Prints the help for `kizz graph` and exits with status 0.

### Exit statuses

* 2 until the command is implemented.

## `kizz image`

Planned: `kizz image` will build container images, reusing each layer while its traced inputs remain unchanged.
Currently the command is parsed but not implemented: it prints a scaffold notice and exits with status 2.
Takes no options or arguments other than `--help`.
See [Planned features](@/guide/planned.md).

```sh
kizz image
```

```text
command scaffolded: image
Build container images.
target: <none>
This command is parsed but not wired to behavior yet.
```

### `-h`, `--help`

Prints the help for `kizz image` and exits with status 0.

### Exit statuses

* 2 until the command is implemented.
