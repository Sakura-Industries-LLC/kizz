+++
title = "Starlark API"
weight = 5
+++

This page describes every global, member and function that kizz adds to Starlark, with its parameters,
what it tracks as inputs and outputs, and its side effects.
The [kizz.md format](@/reference/kizz-md.md) describes the blocks that hold task programs,
and [the kizz.md guide](@/guide/kizz-md.md) explains how to write them.

## Overview

A task program is Starlark, a small dialect of Python.
The language itself, its types, statements, operators and built-in functions,
is described by the [Starlark language specification][starlark-spec], not by this site.
Kizz runs programs with the `starlark` crate, version 0.14.2, in its [extended dialect][starlark-dialect].
Besides the standard language, that dialect allows `if` and `for` statements at the top level of a file,
keyword-only parameters after `*`, and type annotations.

The block's source plus every module it loads is the *task program*.
Kizz parses the block with blank lines before it, so the line numbers in Starlark errors are the lines of the `kizz.md`.
Errors in a local module name the module's absolute path and its own lines;
errors in a [remote module](@/reference/starlark.md#remote-modules) name its canonical URL and the revision that was loaded.

Kizz adds these names to Starlark's standard built-in functions:

* [`run()`](@/reference/starlark.md#run) runs a command and returns its result.
* [`env`](@/reference/starlark.md#env-1) reads the caller environment and builds the task environment.
* [`fs`](@/reference/starlark.md#fs) reads and writes files and JSON, and inspects the file system.
* [`fetch()`](@/reference/starlark.md#fetch) writes one file of a remote source into the project.
* [`task`](@/reference/starlark.md#task) describes the running task.
* [`json`](@/reference/starlark.md#json) converts between values and JSON text, from the `starlark` crate.
* [`print()`](@/reference/starlark.md#print) prints a line with the task's prefix, held in a build,
  or at once on standard error with `debug = True`.

[`fail()`](@/reference/starlark.md#fail) and [`load()`](@/reference/starlark.md#load) are part of the standard language,
and their entries say what they do in a task.
The other globals are those of the `starlark` crate's standard environment, such as `len`, `sorted`, `getattr` and `type`.

A program runs in one of two places:

* In a task: the block runs from its first line to its last, in every pass of every build that selects the task,
  and once under `kizz run`.
  Every function on this page works there.
* While a module loads: each `load()` evaluates the module's top-level code once for the task that loads it, outside the task.
  There, `fs`, `fetch()`, `env.read()`, `task`, `json`, `print()` and `fail()` work,
  and `run()` and every other `env` function fail the task with an error such
  as `run() cannot be called while the module /path/lib.star is being loaded, outside any task`.
  Functions that a module defines and a task calls act on that task, so their `run()`, `env` and `fs` calls belong to it.

Every file access that a program makes, in the block or while a module loads, is recorded against its task,
apart from accesses to the run directory's `.kizz.json`, which are left out,
because it is [never a dependency](@/reference/kizz-json.md#never-a-dependency).
Kizz uses these records to learn the order of tasks, to list the paths that a failed task looked for and did not find,
and for the report of `kizz run --output`.
They do not decide whether a command runs: each `run()` call has its own cache check.
The program runs again in every pass, so its own reads always see current data.

## `run()`

```starlark
result = run(
    "cargo",
    "build",
    "--release",
    stdin=None,
    env=None,
    cwd=None,
    capture="split",
    stream=False,
    interactive=False,
    always=False,
    untraced=False,
    network=False,
    sockets=False,
    ignore=[],
    track=[],
    timestamps=False,
    machine=[],
    expect=None,
    inline_shell_reason=None,
)
```

Runs one command, a *step* of the task, and returns its result.
Commands are traced unless `untraced = True` is set.
The positional arguments are the program and its arguments, and every other parameter is a keyword argument with a default.
A positional argument can also be a list or tuple, which expands in place, as [`argv`](@/reference/starlark.md#argv) describes.
`run()` works only in a task, not while a module loads.

Each call goes through these stages:

1. Kizz builds the step's specification from the arguments and the task environment.
2. It derives the *step key*, a BLAKE3 hash of the task program's hash and of the values that each entry below marks
   as part of the step key, plus the *occurrence number*: how many identical commands came earlier in the same run of the task.
3. It checks the step's `ignore` and `track` patterns, that a bare program name has a `PATH` in the step's environment,
   and that a [`stdin`](@/reference/starlark.md#stdin) file is a regular file that kizz can read.
   Any of these failures fails the task before kizz starts anything, in every pass, and the call counts as no command that ran.
   A step whose command met a tracer failure earlier in the same build fails again with that error, without a new run.
4. It checks the cache.
   A step whose record holds a cached result, and whose recorded paths and named machine state are unchanged, is a cache hit:
   `run()` returns the recorded exit status and output, and nothing runs.
   An `untraced` or `always` step, every step of a `cache=never` or `interactive=true` task
   and every step under `kizz run --no-cache` get no cache check, so each runs again in every build or `kizz run` that reaches it.
5. Otherwise it looks the program up and runs it.
   Unless `untraced = True`, it traces the command and records every path that the command's process tree touched,
   apart from those that the step's `ignore` patterns match and the run directory's `.kizz.json`,
   which is [never a dependency](@/reference/kizz-json.md#never-a-dependency),
   with the state of each path when the command finished.
   Unless `untraced = True` or [`network = True`](@/reference/starlark.md#network) is set,
   it also denies the command every IPv4 and IPv6 network call that its `network` value does not allow:
   every one under `network = False`, and those outside its rules under a list.
   A denied call kills the command and stops the build, and kizz then stores no record.
   Unless `untraced = True` or [`sockets = True`](@/reference/starlark.md#sockets) is set, it also refuses softly,
   with `ECONNREFUSED`, every connection to a Unix socket that its `sockets` value does not allow and
   that the command did not bind itself; the command goes on.
   In a later pass of the same build, kizz returns the earlier result of an `untraced` or `always` step
   or of a step of a `cache=never` task instead, without running the command; `kizz run` runs its task once, with no later pass.
   It also returns a result that was not cached again, while no path that its run touched has changed.
   Such a result comes back with `cached` set, and a command that could not start fails the task again with the same error.
6. It stores the step record under the step key, and returns the result.

The [caching guide](@/guide/caching.md) explains the cache check,
and the [caching controls](@/guide/caching.md) list every option that changes it.

A step's record holds every parameter as the call gave it, with the positional arguments as their expanded strings,
the program that ran, the exit status, the raw captured output, the paths with their states, the machine state,
the network connections, the refused Unix sockets and the unknown system calls.
Explanations use it to say what changed, and `kizz why` shows it.

### `argv`

The positional arguments: the program, then its arguments.
Each is a string, or a list or tuple whose elements are strings, lists or tuples.

* Type: one or more values given positionally, each a string, a list or a tuple, such as `run("go", "test", "./...")`.
  Each list or tuple expands in place, in order and at any depth, so the command is the flat sequence of its strings.
  An empty list or tuple, `[]` or `()`, adds nothing.
  Each string stays exactly one argument: kizz never splits it on spaces, and an empty string is an empty argument.
  After the expansion the first string is the program.
  There is no default: a call whose arguments hold no string at all, such as `run()`, `run([])` or `run([], ())`,
  fails the task with `run() needs a program: run("program", "argument", ...)`.
* What it does: kizz runs the program directly, without a shell, with these arguments.
  For what a shell would do, such as pipes, chain steps instead,
  as [Prefer steps to inline shell scripts](@/guide/recommended-usage.md#prefer-steps-to-inline-shell-scripts) describes.
  A shell given an inline script, such as `run("sh", "-c", "...")`,
  fails the task unless the call gives [`inline_shell_reason`](@/reference/starlark.md#inline-shell-reason).
  The program is looked up as [Program lookup](@/reference/starlark.md#program-lookup) describes.
* Step key: part of it, word by word, as the expanded strings, so a changed argument gives another step key.
  Forms that expand to the same strings are the same step:
  `run("echo", ["this", "is", "test"])` and `run(["echo", "this"], "is", "test")` both run `echo this is test`,
  and in the same task program, at the same occurrence, they have the same step key and share one cache record.
  Two such calls in one run of a task are identical commands, so the second has the next occurrence number.
  The printed command, explanations, `kizz why`, reports and the step record all show the expanded strings.
* Tracks: the arguments themselves, through the step key.
  A program found through `PATH` is a dependency, with every location the lookup checked.
* Side effects: those of the command, which kizz does not limit.

Lists let a program build its command by logic, rather than write every argument literally.
An optional argument can be a variable that holds the argument in a list when it is wanted, and `[]` when it is not:

```starlark
release = ["--release"] if "release" in task.args else []
run("cargo", "build", "--locked", release, expect=[0])
```

Under `kizz run` with the argument `release`, this runs `cargo build --locked --release`, and otherwise `cargo build --locked`.
In the same way, `run("cargo", "test", task.args)` passes the arguments of `kizz run` through, each as one argument,
and with no arguments it runs `cargo test`.
The same list may appear more than once: with `opt = ["-v"]`, `run("tool", opt, "x", opt)` runs `tool -v x -v`.

Only strings, lists and tuples are accepted, and no other value is converted to a string.
Any other value, such as an int, a bool, `None`, a dict, a `range` or a `run_result`,
fails the task with an error that names its argument, its index path and its type,
such as `run(): argument 3 is of type int, not a string, list or tuple` for `run("head", "-n", 5)`,
or `run(): argument 2 at [1][0] is of type NoneType, not a string, list or tuple` for `run("p", ["a", [None]])`.
Arguments are counted from 1 among the positional arguments, and the index path is Starlark indexing into that argument,
so `argument 2 at [1][0]` names `x[1][0]`, where `x` is the second positional argument.
The type is the name that Starlark's `type()` gives; `str()` converts a number when one is wanted, as in `str(5)`.

A list or tuple that contains itself, directly or through other lists or tuples, fails the task where it is met again,
such as `run(): argument 2 at [1] is a list that contains itself` for `a = ["x"]`, `a.append(a)` and `run("p", a)`; for a tuple,
the message says `tuple`.

The expansion visits at most 1,000,000 values, counting every string, list and tuple, the positional arguments included.
Arguments that would expand further, such as `a = ["x"]` followed by twenty-one rounds of `a = [a, a]`,
fail the task with `run(): the arguments expand to more than 1000000 strings, lists and tuples`.

These checks come in the order of the arguments, so `run([], 5)` fails on the type of argument 2, not as a call without a program.
A call whose arguments fail to expand starts no command and stores no record.

### `stdin`

The command's standard input: text, bytes, or a file.

* Type and default: a string, bytes, a [`file`](#the-file-type), or `None`, the default.
  Any other value fails the task with an error that names the accepted kinds and the value's type,
  such as `run(): stdin must be a string, bytes or a file, not int`.
* What it does: with a string, the command reads that text, encoded as UTF-8, from its standard input.
  With bytes, such as `b"\x00\xff"`, it reads them unchanged.
  With a `file`, such as `stdin=fs.file("tmp/list.txt")`, kizz opens the file read-only and makes it the command's standard input,
  without reading it into memory.
  The path is resolved against the task directory, like every `fs` path, not against [`cwd`](@/reference/starlark.md#cwd).
  With `None`, its standard input is `/dev/null`,
  or the terminal for a command marked [`interactive = True`](@/reference/starlark.md#interactive).
  An empty string and `None` are different values, and so are a string and the bytes of its text.
* Errors: a `stdin` file that is missing, is not a regular file, or cannot be read fails the task before the cache check,
  and the command does not start: `run(): stdin file <path>: <reason>`,
  such as `run(): stdin file /work/tmp/list.txt: No such file or directory (os error 2)`.
  The call counts as no command that ran, and kizz stores no record.
* Step key: text and bytes are part of it by their content, so different text or bytes give another step key.
  A file is part of it by its kind and its absolute path only, not by its content,
  so a file with the same path keeps the step key when its content changes.
  Text, bytes and a file never share a step key, even with the same characters.
* Tracks: text and bytes, through the step key.
  A file is an input of the step, recorded as a file that the command read, with its state before the command started,
  so the cache check compares it, and the step runs again when its content changes.
  [`ignore`](@/reference/starlark.md#ignore) patterns apply to it as to any path the command read.
  An [`untraced`](@/reference/starlark.md#untraced) command gets the file the same way, and kizz records nothing.
  The step record holds the text, the bytes or the file's path, and explanations name what changed:
  a file by its path and bytes by their count, such as `` `stdin` changed from text to the file `tmp/list.txt` ``;
  text is shown only with `--verbose`.
* Side effects: none of its own.

### `env`

Variables for this one command, applied to the task environment.

* Type and default: a dict from strings to strings or `None`, or `None`, the default.
* What it does: the command's environment is the task environment with these entries applied: a string sets a variable,
  and `None` removes it.
  The task environment itself does not change, so the next `run()` sees it as before.
* Step key: the command's complete environment, after these entries, is part of it.
  So adding, removing or changing any variable that the command receives gives another step key.
* Tracks: every variable that the command receives, with its value, through the step key.
* Side effects: none of its own.

The [`env`](@/reference/starlark.md#env-1) global builds the task environment, which starts empty.

### `cwd`

The command's working directory.

* Type and default: a string or a [`file`](#the-file-type), or `None`, the default, which means the task directory,
  the directory of the task's `kizz.md`.
* What it does: a relative path is resolved against the task directory, and an absolute path stands for itself.
  A `PATH` entry that is empty or relative, and a program name that holds `/`, are resolved against this directory.
* Step key: the absolute working directory is part of it, so the same command in another directory has another step key.
  A task's steps use the absolute task directory, so a project moved to a new path gets other step keys,
  and its commands run again unless the cache holds valid records made at that path.
* Tracks: the directory, through the step key.
  The `filesystem` and `disk` parts of [`machine`](@/reference/starlark.md#machine) describe the file system that holds it.
* Side effects: none of its own.
  A directory that does not exist keeps the command from starting, which fails the task.

### `capture`

How the command's output is captured.

* Type and default: the string `"split"`, the default, or `"merged"`.
  Any other value fails the task with `run(): capture must be "split" or "merged", not "both"`, naming the value.
* What it does: output is always captured, except for a command marked [`interactive = True`](@/reference/starlark.md#interactive),
  whose result has the empty string in the fields that `capture` gives.
  With `"split"`, standard output and standard error are kept apart, and the result has `stdout` and `stderr`.
  With `"merged"`, both go through one pipe, so their order is exact, and the result has `output`.
* Step key: part of it.
* Tracks: the captured output is stored in the step record, as raw bytes, and replayed on a cache hit.
* Side effects: none of its own.

### `stream`

Whether the command's output is also shown as it comes, under `kizz run`.

* Type and default: a bool, `False` by default.
* What it does: a build never streams: `kizz build` echoes no command's output live, whatever `stream` says,
  and shows captured output only with `--verbose`, once the step ended, or in the block of a failing task.
  Live output is for `kizz run` only, which shows every command's output as it comes, as if each `run()` had `stream = True`:
  its standard error on kizz's standard error, and its standard output or merged stream on kizz's standard output.
  `kizz run` replays the output of a cache hit.
  The output is captured either way, and the program receives it.
  The command's standard input stays `/dev/null` or its `stdin` text, bytes or file;
  [`interactive`](@/reference/starlark.md#interactive) is what gives a command the terminal instead.
* Step key: not part of it, because it changes what kizz shows, not what the command does,
  so a `stream` argument that you add or remove keeps the step's cache entry, as long as the program hash does not change.
* Tracks: nothing; the step record notes the value.
* Side effects: under `kizz run`, output on kizz's standard output and standard error; none in a build.

### `interactive`

Give this one command the terminal, in a task marked [`interactive`](@/reference/kizz-md.md#interactive).

* Type and default: a bool, `False` by default.
* What it does: with `True`, the command has kizz's standard input, output and error, the terminal, and kizz captures nothing of it:
  it reads what the user types and writes straight to the terminal.
  It stays in kizz's process group and session, so the terminal's signals reach it, as the program of `kizz execute`.
  Only `kizz run` runs an interactive task, and before any of its program runs it checks that kizz's standard input is a terminal;
  without one, the task fails at once.
* Errors: in a task that is not marked `interactive`, the call fails the task and refuses to run.
  Together with `stdin`, it fails with
  `run(): interactive=True and stdin cannot be used together: an interactive command reads the terminal`.
  `stream`, `always`, and `untraced` are accepted alongside `interactive=True` with no effect.
  `env`, `cwd`, `expect`, `timestamps`, and `machine` work as usual; `network`, `ignore`,
  and `track` behave as they do for [`untraced`](@/reference/starlark.md#untraced) commands.
* Result: `stdout` and `stderr` (with `capture="split"`), or `output` (with `capture="merged"`), are empty strings.
  `rc`, `signal`, and `expect` work as usual, and `cached` is `False`.
* Step key: included, so the same command with and without `interactive=True` has distinct step keys.
* Tracks: nothing.
  The command is untraced and never cached, and its record stores no observed paths or output.
* Side effects: those of the command, every time its `run()` is reached.

Every command in a task marked `interactive` runs untraced and uncached
(as if `untraced=True` and `always=True`):
no cache check is performed, no prior record is reused
(even for identical commands earlier in the same run), and `cached` is always `False`.
Commands in an interactive task without `interactive=True` still receive `/dev/null`
(or `stdin`) instead of the terminal and capture output normally.
Because they are untraced, their network calls are not filtered and they do not need `network=True`.
[Interactive tasks](@/guide/run.md#interactive-tasks) has a worked example,
and [the `kizz run` reference](@/reference/command-line.md#interactive-tasks) covers terminal checks and signal handling.

### `always`

Whether the command runs in every build that reaches it, even when its cache entry is valid.

* Type and default: a bool, `False` by default.
* What it does: with `True`, the command runs at most once per build, when a pass first reaches it, and without a cache check.
  Later passes of the same build return that run's result again, with `cached` set, without running the command.
  Use it for a command whose effect kizz cannot see, such as an upload, a download or a notification.
  Its reason is "marked `always`" when its step key has a record.
  Without one, it gets the reasons of any step key without a record: "never run",
  or what changed since the task's step at that position last ran.
* Step key: not part of it.
* Tracks: everything a run tracks: the command's paths are recorded as for any step,
  so steps that read the files it writes stay cached when it rewrites them with the same content.
* Side effects: those of the command, once in each build that reaches it.

A task marked [`cache=never`](@/reference/kizz-md.md#cache-never) runs every command as if it had `always = True`,
and so does `kizz run --no-cache`.

### `untraced`

Run a command that needs to use ptrace itself, such as kizz's own tracer tests.
Linux permits only one ptrace tracer per process.

* Type and default: a bool, `False` by default.
* What it does: with `True`, disables ptrace and kizz's seccomp filter and runs once in every build that reaches it.
  Later passes reuse only that build's result.
  Another build always runs it again, regardless of other cache options.
  Output capture, `stdin`, the exact environment, working directory, live echo and `expect` still work.
  Every command of a task marked [`interactive`](@/reference/kizz-md.md#interactive) runs this way,
  with or without `untraced = True`.
* Step key: part of it, so traced and untraced commands cannot share a cache entry.
* Tracks: only the engine's program lookup.
  No command inputs, writes or child dependencies are learned.
  The stored result is marked incomplete, reports say tracing was explicitly disabled, and the file hash cache is cleared.
* Side effects: those of the command, once per build.
  There is no dependency-based ordering for its effects.
* Network: an untraced command is not checked at all, by definition, since no tracer sees its calls.
  It may use the network freely under `network = False`, and needs no `network = True`; its connections are not recorded.

The direct child determines the exit status and leads a private process group,
except a command marked [`interactive = True`](@/reference/starlark.md#interactive), which has kizz's standard streams,
with nothing captured, and stays in kizz's process group and session.
Forwarded signals and cancellation reach that group; cancellation escalates to a kill after the normal grace period.
Except in a command marked interactive, the direct child starts with the default action for `SIGINT`,
even when kizz inherited it ignored, so the interrupt of cancellation reaches it.
Remaining group members are killed when the direct child ends.
Commands must keep descendants in that group and wait for their work before exiting.
Only the direct child is configured to die if kizz dies abruptly.
Other descendants can survive, including those that stayed in the original group, because no group cleanup then runs.
Cancellation escalation kills the original group and the direct child, even if it changed groups.
After the direct child ends, stdin closes and output is drained for at most one second or until cancellation.
Remaining open output pipes are closed, and the report marks output as possibly cut short.
Explicitly disabling tracing produces no incomplete-trace warning; the report still records that tracing was disabled.
Use this explicit exception only when tracing prevents a command from working.

### `network`

Allow the command's own network access, such as a tool downloading dependencies.
By default kizz denies it.

* Type and default: `False`, `True`, or a list or tuple of rule strings; `False` by default.
  Any other value, and a list element that is not a string, is an error of `run()`.

| Value | What the command may do | Checks |
| --- | --- | --- |
| `False` | No IPv4 or IPv6 connections; DNS queries receive `REFUSED`. | Every call; the first non-DNS call is denied. |
| A list of rules | Only the rule destinations (by protocol, address, and port) plus DNS lookups for rule hostnames. | Every call, against the step's live allow-list. |
| `True` | Any IPv4 or IPv6 traffic, except DNS to unlisted DNS servers and port 853; Unix sockets follow [`sockets`](#sockets). | None; kizz records connections and queried hostnames. |

* With `False`: kizz checks every IPv4 and IPv6 network call
  (`connect`, and `sendto`, `sendmsg`, and `sendmmsg` with a destination address).
  Port-53 DNS lookups are answered `REFUSED` and recorded rather than killing the command
  (see [DNS lookups](#dns-lookups));
  only fail-closed checks and the [limits of the checks](#limits-of-the-checks) can deny a port-53 call.
  The first other network call is denied with `EACCES`, the command's process tree is killed immediately,
  and the build stops with a failure block naming the step, command, program, protocol, address, port, and network rules
  (see [failures](@/reference/command-line.md#failures)).
  Denied runs are never cached.
  Loopback destinations (`127.0.0.1`, `::1`) are denied like any other IP.
  Kizz also fails closed—killing the tree and stopping the build—on non-native syscalls
  (`int 0x80` or x32),
  sends to `AF_UNSPEC`, or any traced call whose destination or thread registers cannot be read
  (see [denials](@/reference/execute-report.md#denials)).
* With a list: the command may reach only destinations permitted by its rules
  (see [allow-lists](#allow-lists)); any other call triggers the same denial, kill, stop, and fail-closed behavior as `False`.
* With `True`: IPv4 and IPv6 traffic is unrestricted and kizz records connections for observation reports and `kizz why`,
  while still handling port 53 and port 853 as described under [DNS lookups](#dns-lookups).
* Unix sockets are not covered by `network`, which covers IPv4 and IPv6 only, in every mode:
  [`sockets`](#sockets) decides which Unix sockets a command may connect to.
  This includes the sockets of resolver services (`systemd-resolved`, `nscd`); see [DNS lookups](#dns-lookups).
* Untraced commands: commands with [`untraced = True`](@/reference/starlark.md#untraced)
  and all commands in an [`interactive`](@/reference/starlark.md#interactive) task are never filtered, do not need `network = True`,
  and perform no allow-list DNS resolution.
* Step key: `network`, resolved rule addresses, DNS lookups, answers,
  and DNS servers are all excluded from step keys and cache checks—changing them never invalidates cached steps,
  and cache hits perform no DNS lookups.
* Tracks: IPv4 and IPv6 socket destinations and queried hostnames
  (up to 1024 distinct names per command plus an overflow count;
  see [names looked up](@/reference/execute-report.md#names-looked-up)) appear in observation reports and `kizz why`.
  They are diagnostic records, never build dependencies.
  Unix sockets are covered by [`sockets`](#sockets), not by `network`.
* Side effects: commands with `True` or a list cache normally; pass `always = True` if a step must fetch fresh data on every build.
  Kizz's own network requests ([`fetch()`](@/reference/starlark.md#fetch), remote `load()`, and allow-list DNS lookups) are never
  restricted by `network`.
* Limits: see [Limits of the checks](#limits-of-the-checks).

```starlark
run("cargo", "fetch", "--locked", network=["index.crates.io", "static.crates.io"], expect=[0])
run("git", "fetch", "origin", network=["TCP:140.82.112.0/20:22", "TCP:[2a0a:a440::/29]:22"], expect=[0])
```

#### Allow-lists

A rule is `[PROTO:]HOST[:PORT]`:

* `PROTO` is `TCP`, `UDP` or `ANY`, in any case, and `ANY` by default.
* `HOST` is an IPv4 address, an IPv6 address, a block of addresses in CIDR form, or a host name.
  An IPv6 address or block with a port is written in brackets; without a port the brackets are not needed.
* `PORT` is 1 to 65535, and 443 by default.

| Rule | Means |
| --- | --- |
| `1.2.3.4` | `ANY:1.2.3.4:443` |
| `dogs.com` | `ANY:dogs.com:443` |
| `UDP:1.1.2.3:1234` | UDP to `1.1.2.3`, port 1234 |
| `TCP:[2001:db8::1]:22` | TCP to `2001:db8::1`, port 22 |
| `2001:db8::1` | `ANY:[2001:db8::1]:443` |
| `TCP:140.82.112.0/20:22` | TCP to any address of `140.82.112.0/20`, port 22 |
| `ANY:192.30.252.0/22` | any protocol to any address of `192.30.252.0/22`, port 443 |
| `UDP:[2a0a:a440::/29]:443` | UDP to any address of `2a0a:a440::/29`, port 443 |
| `2a0a:a440::/29` | `ANY:[2a0a:a440::/29]:443` |
| `UDP:8.8.8.8:53` | plain DNS to `8.8.8.8`, an allowed DNS server |

* Protocol: a `TCP` rule allows TCP only, MPTCP included, so it blocks UDP to the same address and port,
  and a `UDP` rule allows UDP only; a socket of any other protocol matches only an `ANY` rule.
  Kizz learns the protocol from the socket itself.
* Address: an IPv4-mapped IPv6 destination, `::ffff:a.b.c.d`, matches as its IPv4 address,
  and the scope of an IPv6 destination is ignored.
  Loopback addresses need rules like any other, and a rule always names one port: there is no rule for every port.
* Blocks: a block matches every address in it, on its rule's protocol and port.
  Its prefix is 0 to 32 for IPv4 and 0 to 128 for IPv6; `/32` and `/128` are single addresses,
  and `/0` is every address of the family on that port.
  A block is never looked up, and never enters the name cache.
* Errors: an invalid rule is a Starlark error of `run()` when the program runs, with its location,
  and the message quotes the rule and says what is wrong.
  These are invalid: an empty rule; a rule that names no host, such as `TCP:` or `:443`; an unknown protocol,
  such as `HTTP:example.com`; a wildcard, such as `*.example.com`; a host that is neither an IP address nor a valid host name;
  a port of 0, or one that is not a number up to 65535; an IPv6 address or block with a port but without brackets,
  such as `2001:db8:::22`; text in brackets that is not an IPv6 address, such as `[1.2.3.4]:22`, or a missing closing bracket;
  text after the closing bracket; a prefix on a host name; a prefix that is not a number from 0 to 32 for IPv4,
  or 0 to 128 for IPv6; a block with host bits set, such as `140.82.112.1/20`, whose message names the block of that prefix,
  `140.82.112.0/20`; and a block of IPv4-mapped IPv6 addresses, such as `::ffff:0:0/96`,
  whose message names the IPv4 block to write.
  Always write an IPv6 address or block with a port in brackets.
  Without them, `2001:db8::1:22` is a valid address, `2001:db8::1:22` on port 443, and not port 22;
  and `2a0a:a440::1/29:22` reads as the prefix `29:22`, whose message says only that this prefix is not a number.
  A rule such as `localhost:abc`, whose prefix is all letters and whose rest is a valid destination,
  is reported as an unknown protocol, `localhost`; for a port, write a number, such as `localhost:8080`.
* DNS: kizz answers every DNS lookup of the command itself, as [DNS lookups](#dns-lookups) describes;
  a list allows no port 53 of any server.
  An A or AAAA question for a name of the list's rules is answered from kizz's own name cache, whatever server the command asked,
  and the addresses of the answer join the step's list with that rule's protocol and port before the command gets the answer.
  The targets of CNAME, HTTPS and SVCB aliases in such an answer may be asked too, and are answered the same way,
  and the `ipv4hint` and `ipv6hint` addresses of an HTTPS or SVCB answer join the list as well.
  A question of another type for such a name, such as TXT, MX or SRV, is answered and adds no address:
  it is forwarded to the server that the command asked when that is an allowed DNS server,
  and otherwise to the first nameserver of `/etc/resolv.conf` only, with no failover to the others,
  and the command gets `SERVFAIL` when that server does not answer within 5 seconds.
  Any other name is answered `REFUSED` as unlisted and recorded, like a probe of a file that does not exist; the command goes on,
  and the build does not stop.
  The allowed DNS servers are the nameservers of `/etc/resolv.conf`,
  the servers of [`--dns-server`](@/reference/command-line.md#dns-server) and `KIZZ_DNS_SERVERS`,
  and the addresses that a rule allows on port 53 for the query's protocol, such as `UDP:8.8.8.8:53`.
  Under an empty list, `network = []`, every lookup is answered `REFUSED`.
  No rule opens port 853, of DNS over TLS or QUIC: kizz refuses it softly in every mode.
* The address probe of glibc: `getaddrinfo` sorts the addresses it found by connecting a UDP socket to each, which sends nothing,
  often to port 0.
  So a UDP `connect` to port 0 is allowed for any address, and a UDP `connect` to another port is allowed when some rule,
  of any protocol, allows its address, by name, address or block, and that port.
  A socket connected only this way can never send: kizz shuts it down for writing before the `connect` runs, and that is permanent,
  so the socket stays unable to send even after a later `connect` that a rule allows exactly.
  If kizz cannot shut it down, the call is denied as a socket not inspected.
  A `connect` of any other protocol, and every send, needs a rule that matches exactly.
* Each step has its own list: its command gets the addresses of its own rules only; another step's rules,
  and the names that other steps looked up, grant it nothing.

#### Names in rules

Kizz resolves the host names of a step's rules itself, just before the step's command starts,
and only when the step's cache check misses; a cache hit, and an untraced command, look nothing up.
It asks the system resolver, the nameservers of `/etc/resolv.conf` and the names of `/etc/hosts`,
and the servers of [`--dns-server`](@/reference/command-line.md#dns-server)
and [`KIZZ_DNS_SERVERS`](@/reference/environment.md#kizz-dns-servers), all at once, for both IPv4 and IPv6 addresses,
and takes the union of their answers.
A name that no resolver gave an address for fails the step before its command starts:
the failure names each such name with what each resolver answered, and the resolvers asked.
It is an ordinary failure, not a denial, so the build does not stop for it.

The answers go into one name cache, in memory, that every step of the `kizz build` or `kizz run` shares, and that is never stored.
The cache is a lookup table and grants nothing: it saves lookups, and steps that name the same host share one.

* Each address keeps the TTL of its answer, and a TTL under 30 seconds counts as 30.
* When a step needs a name whose latest answer is older than half its smallest TTL, kizz looks the name up again;
  steps that need it at the same moment wait for that one lookup.
  Nothing is looked up in the background.
* An old address stays valid until its own TTL expires, so the step's allow-list holds the union of all unexpired answers.
  If a subsequent refresh returns no addresses, existing unexpired addresses are kept.
* A hostname with no unexpired addresses whose latest lookup failed remains unresolved for the rest of the invocation
  and is not queried again.
* A step's allow-list updates live while the command runs:
  addresses returned by kizz for the command's DNS queries of rule hostnames
  (and their CNAME aliases),
  along with any new addresses added to the name cache, are added to the allow-list and remain valid until the command finishes.
  The pre-warmed name cache still covers names that bypass plain DNS—such as `/etc/hosts`,
  [`gethostname()`](#gethostname) via `nss-myhostname`, mDNS, and tools using DNS over HTTPS exclusively.

#### DNS lookups

<!-- rumdl-disable-next-line MD057 -->
![Diagram showing kizz intercepting port-53 DNS calls to a per-command loopback endpoint, soft-refusing port 853 and Unix sockets that sockets does not allow, and enforcing the live allow-list on all other IPv4 and IPv6 traffic](../../diagrams/dns-interception.png)

Kizz intercepts every plain-DNS query from a traced command in every `network` mode.
When a command starts, kizz binds a per-command loopback DNS endpoint on `127.0.0.1` and `[::1]` (UDP and TCP).
Every `connect`, `sendto`, `sendmsg`, or `sendmmsg` to port 53 is redirected to that endpoint,
and replies on unconnected sockets rewrite the source address back to the server the command originally queried
so strict resolvers accept them.
Untraced commands are not intercepted.

* With `False`: every query receives `REFUSED` and is recorded.
  The command continues and the build emits a `step(s) with DNS lookups refused` [warning](@/reference/command-line.md#warnings).
  To inspect what a command queries without blocking it, use [`kizz execute`](@/reference/command-line.md#kizz-execute).
* With a list: handled according to the step's [allow-lists](#allow-lists)
  (allowed hostnames and their aliases are answered from kizz's name cache and added to the live allow-list;
  unlisted names receive `REFUSED`).
* With `True` (and `kizz execute`): queries are forwarded to the destination server if it is an allowed DNS server
  (a nameserver in `/etc/resolv.conf`, [`--dns-server`](@/reference/command-line.md#dns-server), or `KIZZ_DNS_SERVERS`)
  so tools like `dig @server` keep their expected view while kizz records the answers.
  Queries to any other server receive `REFUSED`.
* Encrypted DNS: in every mode (including `True`), TCP/UDP calls to port 853
  (DNS over TLS or QUIC) are soft-refused with `ECONNREFUSED` without killing the command, prompting fallback to plain DNS.
  DNS over HTTPS (port 443) cannot be distinguished from ordinary HTTPS; its queries are not intercepted,
  and allow-list rules rely on kizz's pre-warmed name cache.
* Resolver services: a build has no special case for the sockets of `systemd-resolved` (`/run/systemd/resolve/io.systemd.Resolve`)
  and `nscd` (`/run/nscd/socket`; glibc's `nscd` client connects to `/var/run/nscd/socket`), in either spelling.
  Under the default `sockets = False` they are soft-refused with `ECONNREFUSED`, like any Unix socket,
  so glibc falls back to `/etc/hosts` and plain DNS.
  Allowing them with [`sockets`](#sockets) lets lookups through them bypass interception
  (they then rely on the pre-warmed name cache).
  [`resolver_sockets()`](@/stdlib/os-linux.md#resolver-sockets) of the standard library returns their patterns.
  [`kizz execute`](@/reference/command-line.md#kizz-execute) always refuses them; no variable changes that.
* IPv6 fallback: port-53 calls to IPv6 nameservers are also soft-refused when `::1` is unavailable,
  allowing the resolver to try its next server.
* Reporting: soft refusals appear in observation reports and under `--verbose`
  (see [soft refusals](@/reference/execute-report.md#soft-refusals)).
  The DNS soft refusals are never persisted; a refused Unix socket, such as a resolver socket,
  is kept in the step record and listed by [`kizz why`](@/reference/command-line.md#kizz-why), as [`sockets`](#sockets) describes.
  Each queried hostname is recorded once with its query count and either its returned addresses or `REFUSED` reason
  (up to 1024 distinct names per command; see [names looked up](@/reference/execute-report.md#names-looked-up)).
  Connections and denials annotate IPs with matching hostnames, such as `connect to TCP 140.82.112.3:443 (github.com)`.
  DNS queries are never part of step keys or cache checks.

#### Shared addresses

Enforcement is by resolved IP address, protocol, and port—never by hostname.
A rule for a site behind a shared CDN or shared hosting IP also permits other sites served on the same IP and port.
CIDR rules allow every address in the block, so prefer the narrowest blocks a service publishes.

#### Limits of the checks

* Kizz checks calls that specify a destination (`connect` and destination-addressed sends).
  Already-connected sockets (inherited or received over a Unix socket), `bind`, and `listen` are not filtered.
* Rotating DNS records and disagreeing resolvers no longer cause false denials for plain-DNS tools,
  because kizz answers their queries from its own name cache.
  Tools that bypass port-53 interception (such as DNS-over-HTTPS-only clients) can still resolve an IP outside kizz's cache
  and be denied; allow the service's published CIDR blocks for those tools.
* Syscall checks happen on entry before the kernel executes the call.
  A concurrent thread sharing the descriptor table could `dup2` a different socket onto the same fd
  or mutate the destination buffer in between.
  For `connect`, kizz re-verifies the peer after the call returns; UDP sends are checked on entry only,
  so a raced fd swap could bypass the check or leave a UDP probe socket un-shut-down.
  The same TOCTOU window applies to port-53 destination rewrites under `network=False` and allow-lists.
* Port-53 redirection temporarily overwrites the destination address in the tracee's memory and restores it on syscall exit.
  A concurrent thread could overwrite an unconnected send's destination between kizz's write and the kernel's read;
  kizz detects mismatches on exit under `False` and allow-lists, unless the change is reverted before exit.
  If a thread swaps both the destination and the socket fd via `dup2` during a `connect`,
  kizz's inspected fd may have no peer and the call passes.
* If a call's destination memory buffer partially overlaps another in-flight redirect in the same process,
  kizz soft-refuses it with `ECONNREFUSED` (`memory not written`).
  Processes sharing memory via `clone(CLONE_VM)` without `CLONE_THREAD` are not tracked together for overlap detection.
* Mutating receive buffers during `recvfrom`, `recvmsg`,
  or `recvmmsg` can prevent kizz from rewriting the DNS reply's source address.
* A socket connected to port 53 is connected to kizz's loopback endpoint,
  so `getpeername` reports the loopback endpoint rather than the original nameserver.
* Kizz inspects sockets via the thread-group leader's descriptor table.
  Under an allow-list, calls from a thread whose leader has exited
  (e.g. after `pthread_exit` on the main thread)
  or that uses a private descriptor table are denied fail-closed as `socket not inspected` (never a false allowance).
  Kizz does not currently use `PIDFD_THREAD`.

For working examples, see `kizz.md` and `build/common.star` in the kizz repository,
and the [standard library](@/guide/stdlib.md) for reusable network helpers.

### `sockets`

Allow the command's own connections to Unix sockets, such as an SSH agent or a database server's local socket.
By default kizz refuses them softly.

* Type and default: `False`, `True`, or a list or tuple of pattern strings; `False` by default.
  Any other value, and a list element that is not a string, is an error of `run()`.

| Value | What the command may do | Checks |
| --- | --- | --- |
| `False` | No Unix socket connections, except to its own sockets. | Every call; each other socket is refused softly. |
| A list of patterns | Only the sockets that a pattern matches, and its own sockets. | Every call, against the patterns. |
| `True` | Any Unix socket. | None; kizz records connections. |

* What it does: kizz checks every `connect`, and every `sendto`, `sendmsg`, and `sendmmsg` with a destination address,
  to a Unix socket, by path or abstract name, in every [`network`](#network) mode; `network` covers IPv4 and IPv6 only,
  so `network = True` allows no Unix socket.
  Under `False` or a list, a call to a socket that is neither allowed nor the command's own is refused softly:
  it fails with `ECONNREFUSED`, the command is not killed, the build does not stop, and there is no denial.
  A `sendmmsg` with one such message is refused whole.
  The decision comes before the call, so a `connect` to a path where nothing listens, or nothing exists, is refused the same way.
  A refused call is recorded as no connection and shows under `--verbose` and in observation reports
  as a [soft refusal](@/reference/execute-report.md#soft-refusals), with the kind `unix_socket`.
  Unlike the other kinds of soft refusal, which are live data only, the refused sockets are kept in the step record,
  and [`kizz why`](@/reference/command-line.md#kizz-why) lists them, also for a cached step,
  each with the path that a pattern must match.
  It gives no warning, and neither does an allowed connection.
* Patterns: a path pattern is a glob over the socket path that the kernel will reach:
  kizz resolves the path that the command gave within the command's root, a relative one from its working directory,
  with every `..` and every symbolic link resolved, the final component included, and matches that path alone.
  So `sockets=["/tmp/**"]` does not allow `/tmp/../run/docker.sock`, a link under `/tmp` to a socket elsewhere is refused,
  and a link elsewhere to a socket under `/tmp` is allowed.
  A pattern must name the resolved spelling: where `/var/run` is a link to `/run`, `["/var/run/x.sock"]` matches nothing,
  and `["/run/x.sock"]` matches both `/run/x.sock` and `/var/run/x.sock`.
  A path that cannot be resolved, such as a missing one, a directory that cannot be searched, or a loop of links,
  is refused softly too, not failed with `ENOENT`.
  `--verbose`, observation reports and `kizz why` show the path as the command gave it and, when the two differ, the resolved path,
  such as `unix /tmp/link.sock (resolved to /run/s.sock)`.
  `*` and `?` stay within one path component, `**` crosses components, `[...]` is a character class,
  and a backslash escapes the next character.
  A path pattern must start with `/`; `~` and variables are not expanded.
  An abstract socket is written `@name`, and the glob after the `@` is matched against the name as kizz prints it,
  each byte that is not printable ASCII as `\xNN`; in it `*`, `?`, and `[...]` work as usual, `**` is the same as `*`,
  and a backslash is a literal character.
  A path pattern matches no abstract name, an abstract pattern matches no path,
  and a socket path that is not valid UTF-8 matches no pattern, so only `True` allows it.
  An empty list allows no socket, the same as `False`.
  An invalid pattern, such as an empty one, a relative one, `@` alone, or a glob with an unclosed `[`,
  is an error of `run()` with its location, and the message quotes the pattern.
* The command's own sockets: a socket that a process of the command's own process tree bound is always allowed, under every mode:
  by its path while the path still names the same socket file
  (the same device and inode numbers), or by its abstract name in the network namespace where it was bound.
  A path that another process bound again, with another inode, is not the command's own,
  and neither is a socket that another step's command, or any process outside the tree, bound.
  `bind` and `listen` are never refused.
* Untraced commands: commands with [`untraced = True`](@/reference/starlark.md#untraced)
  and all commands in an [`interactive`](@/reference/starlark.md#interactive) task are not checked.
* Step key: `sockets` and its patterns are excluded from step keys and cache checks, and are never stored,
  so changing them never invalidates cached steps.
* Tracks: the sockets that the command connected or sent to appear in observation reports and `kizz why`.
  They are diagnostic records, never build dependencies.
* Side effects: none of its own; commands with `True` or a list cache normally.
* Limits:
    * Sockets inherited already connected, sockets received over a Unix socket, and `socketpair` are not checked.
    * The resolution comes before the call:
      a link or a directory swapped between kizz's check and the kernel's own lookup lets the call reach another socket.
    * A call whose destination kizz cannot read is judged by `network`: under `network = True` it runs unchecked,
      as does a socket call through the 32-bit `int 0x80` or the x32 interface;
      under `False` or a list it is denied as [`network`](#network) describes.
    * As for IPv4 and IPv6 sends, another thread can rewrite a destination between the check and the kernel's copy of it,
      and kizz does not check the peer of a Unix `connect` afterwards.
    * The own-socket rule: the socket file can be replaced between the check and the kernel's own lookup;
      another socket file hard-linked or renamed over the path between the `bind` and kizz's check of it,
      or a relative `bind` whose working directory another thread changed in between, can be recorded as the command's own;
      an inode number can be used again after the command's socket is closed and its file removed;
      an abstract name stays the command's own for the rest of the run, also after its socket is closed;
      and a `bind` without a name, for which the kernel picks an abstract name, and a socket inherited already bound,
      are not the command's own.

```starlark
run("git", "push", "origin", "main", network=["TCP:140.82.112.0/20:22"], sockets=["/run/user/*/ssh-agent.socket"], expect=[0])
```

The standard library's [`stdlib/os/linux.star`](@/stdlib/os-linux.md) returns ready-made patterns:
[`ssh_agent_sockets()`](@/stdlib/os-linux.md#ssh-agent-sockets) for an SSH agent
and [`resolver_sockets()`](@/stdlib/os-linux.md#resolver-sockets) for the name resolver services.

### `ignore`

Paths that are not recorded as dependencies of this step.

* Type and default: a list or tuple of pattern strings, empty by default.
* What it does: when the command finishes, every path that a pattern matches is left out of the step's record.
  When recording or checking a directory listing, kizz matches each entry by its full path and leaves out matching entries.
  So ignore only what the command can rebuild by itself, such as a tool's own cache.
  Kizz counts the ignored accesses, and `kizz why` reports the count for each step.
  Kizz adds no pattern of its own.
  Separately from the patterns, kizz always leaves out the accesses to the `.kizz.json` of the directory where kizz runs,
  and counts them with the ignored accesses; no pattern undoes that,
  as [the .kizz.json file](@/reference/kizz-json.md#never-a-dependency) explains.
* Patterns are matched against absolute paths:
    * A pattern that starts with `re:` is a regular expression, in the syntax of the Rust `regex` crate,
      which matches anywhere in the path unless it is anchored with `^` and `$`.
    * Any other pattern with `*`, `?`, `[` or `{` is a glob: `*` and `?` stay within one path component, `**` crosses components,
      `[...]` matches one character of a set, and `{a,b}` matches either alternative.
    * Every other pattern is a path, which matches exactly that path.
    * A relative path or glob is anchored at the task directory, and an absolute one stands for itself.
    * A leading `~/` means the caller's home directory, the absolute `HOME` that kizz was started with.
    * Paths are compared as the tracer reports them, normalized, so `a/./b` and `a//b` match `a/b`.
* Step key: part of it, as written, so changing a pattern gives another step key.
* Tracks: the patterns, through the step key, and the number of ignored accesses, in the step record.
* Side effects: none.
* Errors: an invalid glob, an invalid regular expression, and a `~/` pattern when `HOME` is unset or not absolute fail the task.
  Kizz checks the patterns of every call, before its cache check, and stores no record for such a call.

Starlark variables make reusable sets of patterns:

```starlark
GO_CACHE = ["~/.cache/go-build/**"]

run("go", "build", "./...", ignore=GO_CACHE, expect=[0])
```

### `track`

Paths under `/proc` and `/sys`, or that symbolic links lead there, whose content counts as an input of this step.

* Type and default: a list or tuple of pattern strings, empty by default,
  in the forms of [`ignore`](@/reference/starlark.md#ignore).
* What it does: kizz records every access to `/proc` and `/sys` that `ignore` does not leave out,
  but by default never compares those paths, because they are kernel interfaces that change on every read.
  The same holds for a path that symbolic links lead into them, such as `/dev/stdin` or `/dev/fd/3`:
  the object that it reaches is not compared, while the links on the way are compared by their targets.
  A path of either kind that the command touched and that a `track` pattern matches is recorded with its state,
  and a regular file's content is read and hashed again at that time.
  The pattern is matched against the path that the command used, such as `/dev/stdin`, not against where it leads.
  The cache check reads it again and compares it, so a change runs the step again.
* A pattern has no effect on a path that is not under `/proc` or `/sys` and does not lead there through symbolic links,
  which is compared anyway, or on a path that `ignore` matches.
  Per-process paths such as `/proc/self` and `/dev/stdin` describe kizz when it checks the cache, not the command.
  So tracking them is rarely useful.
* Step key: part of it, as written.
* Tracks: the content and state of each matching path that the command touched, under `/proc` or `/sys` or leading there.
* Side effects: none.
* Errors: as for `ignore`.

```starlark
run("./configure", track=["/proc/cpuinfo"], expect=[0])
```

### `timestamps`

Whether a new timestamp of a used file or directory is a change.

* Type and default: a bool, `False` by default.
* What it does: by default, a regular file that the step read or ran is unchanged when its content is the same,
  even when its modification or change time is new, and the times of a directory are not compared.
  With `True`, a different modification or change time of a regular file that the step read or ran, or of a directory that it read,
  listed or checked, is a change of its own, even when the content is the same.
  A regular file that the step only checked or wrote has no hash, so all its metadata, its times included, is compared,
  with or without `timestamps`; a directory that the step only wrote is not compared by its times.
  Use it for tools such as `tar` and `zip`, which store the timestamps of what they pack.
  Access times, and the times of a symbolic link itself, are not compared.
* Step key: part of it.
* Tracks: the times of the paths that the step used, which the record holds in any case.
* Side effects: none.

### `machine`

The parts of the machine state that count as an input of this step.

* Type and default: a list or tuple of part names, empty by default.
* What it does: kizz records the whole machine state, as the command starts, with every step that runs.
  A part named here is compared in the cache check, for the record's working directory,
  and a step runs again when a value of a named part differs from the recorded one.
  The explanation names each changed value, with its old and new value.
  A step key's machine state is compared at most once per build, and not after its step ran in that build,
  so a part that keeps changing runs the step at most once per build.
* The parts:
    * `kernel`: the kernel release and version;
    * `limits`: every resource limit, soft and hard;
    * `affinity`: the CPUs that the command may run on;
    * `memory`: the total and the available memory;
    * `filesystem`: the type and mount flags of the file system that holds the working directory;
    * `disk`: the size and free space of that file system.
* Available memory and free space change on almost every build, so a step that names `memory` or `disk` runs on almost every build.
* Step key: the names are part of it, sorted and without repeats, so their order does not matter.
* Tracks: the named parts' values, which the record holds with the rest of the machine state.
  `kizz why` shows the parts that a step names, and every part with `--verbose`.
* Side effects: none.
* Errors: an unknown name fails the task,
  with `run(): machine has no part "cpu"; the parts are kernel, limits, affinity, memory, filesystem and disk`.

The host name, the user's credentials, the umask, the machine architecture and the CPU model are not per step:
they are the cache's identity, which the [caching guide](@/guide/caching.md#the-cache-identity) describes.

### `expect`

The exit codes that are acceptable, so that any other exit fails the task.

* Type and default: `None`, the default, or a list or tuple of integers.
* What it does: with `None`, `run()` returns whatever the exit status, and the program decides what it means.
  With a list, the task fails when the command exits with a code that is not in it, or when a signal killed it.
  An empty list accepts no exit.
  The check applies to a result from the cache too, so such a step fails again on a cache hit.
* When it fails the task in a build, the task's lines say `FAIL`, and when the build ends its block shows the command,
  its working directory, its exit status with the codes that `expect` accepts, its captured output, then the Starlark error:

```text
━━ FAIL Expect  kizz.md:33  step 1 ━━
command: grep oops log.txt
cwd: .
exit: 0 (expect accepts 1)
stdout:
  oops
stderr: none
error: run(): command `grep oops log.txt`: exit code 0, which `expect` does not accept
    --> kizz.md:35:1
     |
  35 | run("grep", "oops", "log.txt", expect = [1])
     | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
     |
  Traceback (most recent call last):
    * kizz.md:35, in <module>
        run("grep", "oops", "log.txt", expect = [1])
```

  A command killed by a signal shows `signal:` and the signal's name in place of `exit:`.

* A step without `expect` whose command exits with a non-zero code or is killed by a signal is *unchecked*,
  unless the program checks its result, as [Checking a result](@/reference/starlark.md#checking-a-result) describes.
* Step key: not part of it, because it changes what the program does with the result, not what the command does.
* Tracks: nothing; the step record notes the value.
* Side effects: none of its own.

### `inline_shell_reason`

Why the step runs a shell with an inline script, such as `run("sh", "-c", "...")`, instead of plain commands.

* Type and default: `None`, the default, or a string of at least 20 characters after trimming white space.
  A shorter string, an empty one or one of only white space fails the task with a message that gives the minimum and the length;
  a value of another type fails it with the type named.

* What it does: records the reason with the step, trimmed.
  It is required for a shell with an inline script; give it only when the step cannot be expressed as plain commands,
  chained through files or `stdin`, or when doing so is worse
  ([Prefer steps to inline shell scripts](@/guide/recommended-usage.md#prefer-steps-to-inline-shell-scripts)).
  Given on a call that is not a shell with an inline script, it is accepted and ignored: not stored and not listed,
  so that a helper can pass it through.
  [`kizz why`](@/reference/command-line.md#kizz-why) shows it under the step's command,
  `kizz build --verbose` and `kizz run --verbose` print it under the step's line when the step runs,
  and [`kizz why --inline-shell-reasons`](@/reference/command-line.md#inline-shell-reasons) lists every step that gave one,
  for review.
  The check looks at the expanded arguments and `stdin` of each `run()` call, `interactive` and `untraced` ones included,
  before anything runs or is looked up.
  The program is a shell, `sh`, `bash`, `dash`, `zsh`, `ksh`, `mksh`, `ash` or `fish` at any path, or `busybox sh` or `busybox ash`,
  also after a leading `env` with its options and `NAME=value` arguments.
  Its script is inline when it is given with `-c`
  (alone or in a group such as `-ec`; for `fish` also `--command`, `-C` and `--init-command`),
  or when `stdin` is text or bytes and the shell has `-s` or no script operand.
  A shell that runs a script file, or reads a `file` on `stdin`, is not checked, and neither is what a command starts,
  such as a `make` recipe that runs `sh -c`.
  The check is best-effort: it catches the common cases and is not foolproof.
  Without a reason, such a call fails the task with the location of the call, starts no command and stores no record:

  ```text
  error: run(): this call runs `sh` with an inline script given with `-c` and gives no inline_shell_reason. kizz steps replace inline shell scripts: one `run()` for each command, `stdin=` or files under `tmp/` in place of pipes and `>`, `cwd=` and `env=` in place of `cd` and `export`, and Starlark for conditions and loops, so that each step is cached and explained on its own. Rewrite this call as such steps; see https://sakura-industries-llc.github.io/kizz/guide/recommended-usage/#prefer-steps-to-inline-shell-scripts. Add `inline_shell_reason="..."` (at least 20 characters, saying why) to this `run()` only if the step cannot be expressed with those alternatives, or if expressing it that way would be clearly worse, such as when the shell itself is what a test checks.
  ```

* Step key: not part of it, so changing only the reason does not run the step again by itself.
  A reason written as a literal in the task program still changes the task program's hash,
  so its step runs again and its record holds the new reason.
  A reason computed from a value outside the program, such as an environment variable, can be stale in a cached record.

* Tracks: nothing; the step record keeps the reason.

* Side effects: none of its own.

### Program lookup

* A program name without `/` is looked up in the `PATH` of the command's environment: the task environment with `env` applied.
  Kizz's own `PATH` is not used.
* Without `PATH` in that environment, a bare name fails the task before its cache check, and kizz stores no record for such a call.
  The message says that a program name without `/` is looked up in the task environment's `PATH`,
  and that the task environment has none: "set it with `env.set("PATH", ...)` or inherit it with `env.inherit("PATH")`".
* The directories of `PATH` are tried in order, as `execvp` tries them.
  An empty entry means the working directory, and a relative entry is resolved against it.
* The first location that holds a regular file with an execute bit is the program.
* Every location checked is recorded as a dependency of the step, so a program that appears earlier in `PATH` runs it again.
* A name with `/` is not looked up: it is resolved against the working directory.
* Lookup happens only when the step runs, not on a cache hit.

### Failures

These fail the task at the `run()` call, with a Starlark error and the stack:

* a call outside a task, while a module loads;
* a positional argument, or a value inside one, that is neither a string nor a list or tuple, a list or tuple that contains itself,
  or arguments that expand to more than 1,000,000 values, each with the message that [`argv`](@/reference/starlark.md#argv) gives;
* a call without a program, an invalid `capture`, or an unknown `machine` part;
* a shell with an inline script and no [`inline_shell_reason`](@/reference/starlark.md#inline-shell-reason),
  or a reason shorter than 20 characters;
* an invalid `ignore` or `track` pattern;
* a bare program name without `PATH`;
* a tracer failure;
* a program that is not found, or not executable;
* a command that cannot start for another reason;
* an exit that `expect` does not accept.

A program that is not found or not executable is recorded like any other step, with every location checked,
so the step fails again from the cache until a checked location changes, and it runs again when the program appears.
A command that cannot start for another reason, such as one whose `cwd` does not exist, has a result that is not cached.
Within the build it runs again only when a path that it touched changes, and a later build runs it again.
A bare program name without `PATH` and an invalid pattern fail the task before kizz starts anything, in every pass of a build.
Kizz prints no step line and no `run` or `cached` line for such a call, and its task's line shows the failure.
A tracer failure counts as a command that ran and leaves no record, and no later pass of the same build runs that command again.

A program that is not found names every location checked, on the `error:` line of its task's failure block:

```text
error: run(): program `tool` was not found in the task environment's PATH; checked /opt/bin/tool, /opt/other/tool
```

Commands that finished before a failure keep their cache entries.

A program that nests values so deeply that kizz's stack overflows stops kizz itself, not only its task.
Starlark's garbage collector copies nested values recursively,
so a list wrapped in a list thousands of times can overflow the stack between two top-level statements.
Kizz catches the overflow, prints an error that names the task, deletes the lock file and exits with 2:

```text
error: the program of task kizz.md:3 (Deep) overflowed the stack, so kizz stopped; its values are probably nested too deeply
```

The cache stays as a crash leaves it, and the next build runs normally.

### The result, `run_result`

`run()` returns a value of the Starlark type `run_result`, whose attributes depend on the capture mode: `rc`, `signal`,
`stdout` and `stderr`, and `cached`, with `"split"`; `rc`, `signal`, `output` and `cached`, with `"merged"`.
Besides these, the raw captured bytes are `stdout_bytes` and `stderr_bytes` with `"split"`, and `output_bytes` with `"merged"`.
Reading an attribute that the mode does not have is a Starlark error.

* `dir()` lists the attributes, the bytes ones included, and `hasattr` and `getattr` work on them.
* Two results are equal when their exit status, output and `cached` are equal; the output's text decides, not its bytes.
* `print()` and `str()` show every attribute except the bytes ones,
  such as `run_result(rc=0, signal=None, stdout="out\n", stderr="err\n", cached=False)`.
* `json.encode()` and `fs.write_json()` encode a result as an object of its attributes, in the order above, without the bytes ones,
  such as `{"rc":0,"signal":null,"stdout":"out\n","stderr":"err\n","cached":false}`.
* A result exists only while its task runs.

Reading any attribute tracks nothing.
Reading `rc` or `signal` (directly or via `getattr`) marks the result as checked; reading `stdout`, `stderr`, `output`, their bytes,
or `cached` has no side effects and does not mark the result as checked.

The bytes attributes chain binary output into the [`stdin`](@/reference/starlark.md#stdin) of another command unchanged,
where the text attributes would have replaced the bytes that are not UTF-8:

```starlark
archive = run("tar", "-c", "src", expect=[0])
run("gzip", "-9", stdin=archive.stdout_bytes, expect=[0])
```

#### `rc`

The exit code (`int`), or `None` if the command was killed by a signal.

#### `signal`

The terminating signal number (`int`), or `None` if the command exited normally.

#### `stdout`

The command's standard output (`str`, available with `capture="split"`).
Decoded as UTF-8 with invalid bytes replaced by U+FFFD; the cache keeps the raw bytes.

#### `stderr`

The command's standard error (`str`, available with `capture="split"`), decoded like `stdout`.

#### `output`

Merged standard output and standard error in write order (`str`, available with `capture="merged"`), decoded like `stdout`.

#### `stdout_bytes`

The command's standard output as the raw captured bytes
(`bytes`, available with `capture="split"`), unchanged, also where they are not UTF-8.
Reading it does not check the result, and the JSON encoding leaves it out.

#### `stderr_bytes`

The command's standard error as the raw captured bytes (`bytes`, available with `capture="split"`), like `stdout_bytes`.

#### `output_bytes`

Merged standard output and standard error in write order as the raw captured bytes
(`bytes`, available with `capture="merged"`), like `stdout_bytes`.

#### `cached`

`True` if kizz returned a stored result instead of executing the command
(either a cache hit or a repeated result within the same build, such as an `always` step on a later pass); `False` otherwise.

### Checking a result

Without `expect`, a non-zero exit or a signal does not fail the task at its `run()` call: the program decides what it means.
A step's exit is *unchecked* when the command exited with a non-zero code or was killed by a signal, its `run()` had no `expect`,
and the program, by the time it ended, never checked the result.
The program checks a result when it:

* reads `rc` or `signal`, as an attribute or with `getattr`;
* encodes the result with `json.encode()` or `fs.write_json()`, also inside an encoded list or dict.

`hasattr`, `dir()`, printing the result, and reading `stdout`, `stderr`, `output`, their bytes, or `cached` do not check it.
A result from the cache counts like any other.

Once a build settles, kizz warns about each unchecked exit in the results that stand, those of each task's latest run.
The warning names the task, the command and how it ended, and says that the program never read `rc` or `signal`.
A build holds these warnings and counts them on one line among the [warnings](@/reference/command-line.md#warnings),
before the final line, with the first task that left one:

```text
warning: 1 unchecked non-zero exit (--fail-unchecked fails it); first: kizz.md:3; details: kizz why kizz.md:3
```

With `--verbose`, each whole warning follows that line, indented.
`kizz run` warns once the run ends, and repeats the warning in the summary.
[`kizz build --fail-unchecked`](@/reference/command-line.md#fail-unchecked)
and `kizz run --fail-unchecked` make each one fail its task instead.
In a build, the task's failure block then lists each unchecked command with its working directory,
its exit marked `(unchecked)` and its own output, and its `error:` names the option:

```text
━━ FAIL Ignore  kizz.md:3 ━━
command: false
cwd: .
exit: 1 (unchecked)
stdout: none
stderr: none
error: the task program left a non-zero exit unchecked, and `kizz build --fail-unchecked` makes that fail the task
```

## `env`

Reads the caller environment and dotenv files, and changes the task environment.

* The *caller environment* is the environment that kizz was started with, without variables whose name or value is not UTF-8.
  `env.caller()` and `env.inherit()` read it; no other function does, and `run()` does not pass it on.
* The *task environment* starts empty in every run of a task program, and only these functions change it.
  Each `run()` passes it to its command, with the call's [`env`](@/reference/starlark.md#env) entries applied.
* The command's exact environment is part of its step key, so every variable that reaches a command is tracked through it.
  Reading the caller environment is not recorded as an input of its own.
* `env.read()` works while a module loads; every other `env` function works only in a task,
  and fails the task there with an error such
  as `env.set() cannot be called while the module /path/lib.star is being loaded, outside any task`.

```starlark
env.inherit("PATH", "HOME")
env.load_file(".env", defaults={"GOFLAGS": "-trimpath"}, required=False)
env.set("CGO_ENABLED", "0")
run("go", "build", "./...", env={"GOFLAGS": None}, expect=[0])
```

### `env.caller()`

`env.caller(name, default = None)` returns the value of the variable `name` in the caller environment,
or `default` when it is unset.

* Parameters: `name`, a string, given positionally; `default`, any value, `None` by default.
* Returns: a string, or `default`.
* Tracks: nothing; a value that the program passes to a command is tracked there.
* Side effects: none; the task environment does not change.

### `env.inherit()`

`env.inherit(name, ...)` copies the named variables from the caller environment into the task environment.

* Parameters: any number of names, strings, given positionally.
* Returns: `None`.
* A name that the caller environment does not set is skipped, and does not remove a variable of the task environment.
* Tracks: nothing at the call; each copied variable is part of the step key of every later command that receives it.
* Side effects: sets each copied variable in the task environment, replacing its value.

### `env.load_file()`

`env.load_file(path, defaults = {}, required = True)` reads a dotenv file, fills in `defaults` for the variables it does not set,
adds the result to the task environment, and returns it.

* Parameters: `path`, a string or a [`file`](#the-file-type), given positionally, relative to the task directory unless absolute;
  `defaults`, a dict from strings to strings, empty by default; `required`, a bool, `True` by default.
* Returns: a dict of the variables that it added: the defaults, overridden by the file's variables.
* A variable of the file replaces a default of the same name, and both replace a variable that the task environment already has.
* With `required = False`, a missing file means that only the defaults apply.
* Tracks: the file, as a read of the task, or as a probe when it is missing.
  Its variables reach commands through the task environment, so they are part of their step keys.
* Side effects: sets each returned variable in the task environment.
* Errors: a missing file with `required = True`, a file that cannot be read, a syntax error of the file,
  and a default whose name is empty or holds `=`, or whose name or value holds a NUL character.
  A syntax error names the file and the line:

```text
  error: env.load_file(): /work/bad.env:2: expected NAME=value, a comment starting with #, or a blank line, not `not an assignment`
```

### `env.read()`

`env.read(path)` reads a dotenv file into a dict, without changing the task environment.

* Parameters: `path`, a string or a [`file`](#the-file-type), given positionally, relative to the task directory unless absolute.
* Returns: a dict of the file's variables.
* Tracks: the file, as a read of the task, or as a probe when it is missing.
* Side effects: none.
* Errors: a file that is missing or cannot be read, and a syntax error of the file.
* It also works while a module loads.

### `env.set()`

`env.set(name, value)` sets the variable `name` of the task environment to `value`.

* Parameters: `name` and `value`, strings, given positionally.
* Returns: `None`.
* Tracks: nothing at the call; the variable is part of the step key of every later command that receives it.
* Side effects: sets the variable, replacing its value.
* Errors: a name that is empty or holds `=`, and a name or value that holds a NUL character.

### `env.update()`

`env.update(values)` sets every variable of the dict `values` in the task environment.

* Parameters: `values`, a dict from strings to strings, given positionally.
* Returns: `None`.
* Tracks: nothing at the call, as for `env.set()`.
* Side effects: sets each variable, replacing its value.
* Errors: as for `env.set()`; when one entry is invalid, none is set.

### `env.unset()`

`env.unset(name)` removes the variable `name` from the task environment, if it is set.

* Parameters: `name`, a string, given positionally.
* Returns: `None`.
* Tracks: nothing at the call; the variable's absence is part of the step key of every later command.
* Side effects: removes the variable.

### `env.get()`

`env.get(name, default = None)` returns the value of the variable `name` in the task environment, or `default` when it is unset.

* Parameters: `name`, a string, given positionally; `default`, any value, `None` by default.
* Returns: a string, or `default`.
* Tracks: nothing.
* Side effects: none.

### `env.dict()`

`env.dict()` returns the task environment as a new dict.

* Parameters: none.
* Returns: a dict from names to values, sorted by name; changing it does not change the task environment.
* Tracks: nothing.
* Side effects: none.

### `env.clear()`

`env.clear()` empties the task environment.

* Parameters: none.
* Returns: `None`.
* Tracks: nothing at the call; the next commands receive an empty environment, which is part of their step keys.
* Side effects: removes every variable of the task environment.

### Dotenv files

`env.load_file()` and `env.read()` read the same format:

* one assignment per line, `NAME=value`, optionally after `export` and a space or tab;
* blank lines, and lines whose first character other than whitespace is `#`, are skipped;
* a name starts with an ASCII letter or `_`, and continues with ASCII letters, digits and `_`, with no space before `=`;
* an unquoted value is the rest of the line, without the whitespace around it, so a `#` after it is part of the value;
* a value in single quotes keeps every character as written, up to the closing quote;
* a value in double quotes supports the escapes `\n`, `\t`, `\"` and `\\`, and no other;
* only whitespace may follow a closing quote;
* `$` is an ordinary character, because there is no `${VAR}` expansion, which would silently pull values from elsewhere;
* when a file assigns a name twice, the later value wins.

Any other line is a syntax error that names its line, and it fails the task.
Bytes that are not valid UTF-8 are replaced before the file is parsed.

## `fs`

Reads and writes files, and inspects the file system.

* A path is relative to the task directory, also in a module and while a module loads; an absolute path stands for itself.
  Paths outside the project are allowed, because kizz is not a sandbox.
* Every access is recorded against the task, with its kind: a read of a file's content is a `read`,
  an existence check or a path found missing is a `probe`, a directory read is a `list`, and a write is a `write`.
  Accesses to the run directory's `.kizz.json` are left out,
  because it is [never a dependency](@/reference/kizz-json.md#never-a-dependency).
* A write happens only when the content differs, so an unchanged file keeps its timestamps.
  A write that changes a file is a *change*: the task becomes the file's last writer, which orders the tasks of later builds,
  and the pass did work, so the build checks every selected task in another pass.
  `kizz run` runs no further pass.
  A task program may not write the run directory's `.kizz.json`, which kizz owns: a write,
  creation or removal of it by any `fs` function or by `fetch()` fails the task at that call, and nothing is written
  ([never a dependency](@/reference/kizz-json.md#never-a-dependency)).
  A write to a device, a character or block device such as `/dev/null` or `/dev/tty` by the file type the system reports,
  is no change: it is still tracked as a `write`, but it makes no last writer and no further pass.
* Text is UTF-8: bytes that are not valid UTF-8 are replaced with U+FFFD.
* Every `fs` function also works while a module loads.

### `fs.read()`

`fs.read(path)` returns the text of a file.

* Parameters: `path`, a string or a [`file`](#the-file-type), given positionally.
* Returns: a string, with invalid UTF-8 replaced.
* Tracks: a read of the file, or a probe when it is missing.
* Side effects: none.
* Errors: a file that is missing or cannot be read, such as a directory.

### `fs.write()`

`fs.write(path, text)` writes `text` to a file, creating its parent directories, unless the file already holds exactly `text`.

* Parameters: `path`, a string or a [`file`](#the-file-type), and `text`, a string, given positionally.
* Returns: `None`.
* Tracks: a write of the file, whether or not its content changed, and a write of each parent directory that it created.
* Side effects: creates the missing parent directories, and replaces the file's content when it differs.
  Such a write is a change, which makes the task the file's last writer and gives the build another pass,
  unless the file is a device ([`fs`](@/reference/starlark.md#fs)).
* Errors: a directory or file that cannot be created or written.
  A write of the run directory's `.kizz.json` fails the task at once,
  by any spelling of its path and even when the file already holds exactly `text`, because kizz owns that file; nothing is written
  ([never a dependency](@/reference/kizz-json.md#never-a-dependency)).

### `fs.read_json()`

`fs.read_json(path)` returns the JSON value in a file as a Starlark value.

* Parameters: `path`, a string or a [`file`](#the-file-type), given positionally.
* Returns: `None`, a bool, an int for an integer that fits in 64 bits, a float for any other number, a string, a list or a dict.
* Tracks: a read of the file, or a probe when it is missing.
* Side effects: none.
* Errors: a file that is missing or cannot be read, a file that does not hold valid JSON, and a number out of range.

### `fs.write_json()`

`fs.write_json(path, value, indent = 2)` writes `value` to a file as stable JSON, unless the file already holds exactly that text.

* Parameters: `path`, a string or a [`file`](#the-file-type), and `value`, given positionally; `indent`, an int of 0 or more,
  2 by default.
* Returns: `None`.
* The text is stable: object keys sorted by their UTF-8 bytes, each element and member on its own line,
  indented by `indent` spaces per level, `": "` between a key and its value, `[]` and `{}` for empty arrays and objects,
  and a trailing newline.
  So the same value always gives the same bytes, and an unchanged value leaves the file alone.
* A `run_result` is written as an object of its attributes, which checks the result.
* Tracks: a write of the file, whether or not its content changed, and a write of each parent directory that it created.
* Side effects: as for `fs.write()`.
* Errors: a value that has no JSON form, such as a function, a negative `indent`,
  and a directory or file that cannot be created or written.
  A write of the run directory's `.kizz.json` fails the task at once, as for `fs.write()`,
  also when the file already holds exactly that text, because kizz owns that file
  ([never a dependency](@/reference/kizz-json.md#never-a-dependency)).

```starlark
fs.write_json("out/data.json", {"b": [1, 2], "a": True})
```

This writes:

```json
{
  "a": true,
  "b": [
    1,
    2
  ]
}
```

### `fs.exists()`

`fs.exists(path)` returns whether a path exists, following symbolic links.

* Parameters: `path`, a string or a [`file`](#the-file-type), given positionally.
* Returns: a bool; a path that cannot be checked, such as one behind a directory without permission, gives `False`.
* Tracks: a probe of the path, so the path appearing or disappearing is recorded for the task.
* Side effects: none.

### `fs.executable()`

`fs.executable(path)` returns whether a path, following symbolic links, is a regular file that kizz may execute.

* Parameters: `path`, a string or a [`file`](#the-file-type), given positionally.
* Returns: a bool; `True` for a regular file with an execute bit for its owner, its group or others.
  A file without an execute bit, a directory, a missing path,
  a dangling symbolic link and a path that cannot be checked give `False`, and none of them fails the call.
* Tracks: a probe of the path, as [`fs.exists()`](@/reference/starlark.md#fs-exists) does.
  The program runs again in every pass, so a changed execute bit or file type is seen in the next pass.
* Side effects: none.

```starlark
for dir in env.get("PATH", "").split(":"):
    if dir and fs.executable(dir + "/cargo"):
        print(dir + "/cargo")
        break
```

### `fs.list()`

`fs.list(path = ".")` returns the names of the entries of a directory, sorted.

* Parameters: `path`, a string or a [`file`](#the-file-type), given positionally, the task directory by default.
* Returns: a list of names, without `.` and `..`, hidden names included, with invalid UTF-8 replaced.
* Tracks: a list of the directory, or a probe when it is missing.
* Side effects: none.
* Errors: a directory that is missing or cannot be read.

### `fs.glob()`

`fs.glob(pattern)` returns the paths that match a glob pattern, sorted.

* Parameters: `pattern`, a string, given positionally.
* Returns: a list of paths, each written as the pattern's leading directories followed by the matching path below them.
* The pattern is split at its first component that holds a glob character, `*`, `?`, `[`, `]`, `{`, `}` or `\`.
  The components before it name the directory where the search starts, relative to the task directory unless absolute.
  The rest is matched against the paths below that directory.
* `*`, `?`, `[...]` and `{a,b}` stay within one component, and `**` matches any number of components.
  A backslash escapes the character after it.
  Names that start with `.` match like any other.
* Files and directories both match, and symbolic links to directories are followed,
  without following a link back into a directory that the search is in.
* A pattern without glob characters checks its one path, and returns it when it exists.
* A missing starting directory gives an empty list.
* Tracks: a list of every directory that the search read, and a probe of every missing one;
  a pattern without glob characters is a probe of its path.
* Side effects: none.
* Errors: an empty pattern, an invalid pattern, and a directory that cannot be read.

```starlark
for manifest in fs.glob("services/*/package.json"):
    print(manifest)
```

### `fs.file()`

`fs.file(path)` returns a [`file`](#the-file-type) value for a path.

* Parameters: `path`, a string or a `file`, given positionally.
* Returns: a `file` whose `path` is `path`, as written; given a `file`, an equal `file`.
* Tracks: nothing: the path is not read or checked, and it need not exist.
* Side effects: none.
* Errors: no argument, more than one argument, and a path that is neither a string nor a `file`.

```starlark
source = fs.file("data/input.txt")
print(source.path)
```

### The `file` type

A `file` names a file by its path, so that a parameter can tell a path from text.
`fs.file()` creates one.

* `path` is the path as written, relative to the task directory unless absolute, like every `fs` path.
* `str()` gives the path, and `repr()` gives `fs.file("...")`.
* Two `file` values are equal when their paths are, and a `file` can be a dict key.
  A `file` never equals a string.
* `json.encode()` and `fs.write_json()` write a `file` as its path, a string.
* A `file` stands for its path, exactly as the path string would, where a parameter takes one:
  the `path` of [`fs.read()`](@/reference/starlark.md#fs-read), [`fs.write()`](@/reference/starlark.md#fs-write),
  [`fs.read_json()`](@/reference/starlark.md#fs-read-json), [`fs.write_json()`](@/reference/starlark.md#fs-write-json),
  [`fs.exists()`](@/reference/starlark.md#fs-exists), [`fs.executable()`](@/reference/starlark.md#fs-executable),
  [`fs.list()`](@/reference/starlark.md#fs-list), [`fs.file()`](@/reference/starlark.md#fs-file),
  [`env.load_file()`](@/reference/starlark.md#env-load-file) and [`env.read()`](@/reference/starlark.md#env-read);
  the `to` of [`fetch()`](#to); and the [`cwd`](#cwd) of `run()`.
  Any other value there fails the task with a message that names the function and says "a string or a file".
  The [`stdin`](#stdin) of `run()` also takes a `file`, where it means the file's content, not the path as text.
* These take no `file`, because they are not paths: the pattern of `fs.glob()`, the patterns of `ignore` and `track`,
  the module names of `load()`, URLs, and the arguments of a command, which stay strings, lists and tuples.
* A `file` exists only while its task runs, and is never stored.

## `task`

Describes the running task.
Its members are values, not functions, and they cannot be changed.
`task` is also available while a module loads, and describes the task that loads it.

None of them is part of the task program's hash: a value reaches a step key only through what the program passes to a command.

### `task.dir`

Absolute directory containing the task's `kizz.md` (`str`), used as the base for relative paths in `run()`, `env`, and `fs`.
All `task.*` attributes are read-only, track nothing, and have no side effects.

### `task.file`

Absolute path to the task's `kizz.md` (`str`).

### `task.line`

1-based line number of the block's opening fence in `kizz.md` (`int`).

### `task.name`

The task's required name from its opening fence (`str`).

### `task.heading`

The task's matched Markdown heading above the block
(from `doc="..."`, name matching, or the nearest heading above) as plain text, or `None` if there is no heading above it.

### `task.tags`

Canonical lowercase build tags on the block (`tags=[...]`) as a list of strings, in written order without duplicates
(empty if `tags=` is omitted).

### `task.selected`

Requested build tags that selected this task, as a list of canonical lowercase strings in the order passed to `kizz build`
(the intersection of requested tags and `task.tags`).
For `kizz build fix check ci`, a task with `tags=[fix,ci]` sees `["fix", "ci"]` and a task with `tags=[ci]` sees `["ci"]`.
A shared task can branch on `"fix" in task.selected`.
Empty under `kizz run`.

### `task.args`

Arguments passed after `--` to `kizz run`, as a list of strings (empty under `kizz build`).
`task.args` is not part of the task program's hash; arguments affect step keys only when passed to a command.

```starlark
who = task.args[0] if task.args else "world"
run("echo", "hello,", who, expect=[0])
```

Because `run()` expands a list in place, `run("cargo", "test", task.args)` passes every argument to the command,
each as one argument, and adds nothing when `task.args` is empty.

## `json`

The `json` module of the `starlark` crate, which kizz adds to the globals.
It works in a task and while a module loads, tracks nothing, and has no side effect apart from checking the results it encodes.

### `json.encode()`

`json.encode(value)` returns the compact JSON text of a value.

* Parameters: `value`, any value with a JSON form, given positionally.
* Returns: a string; dict keys keep their order.
* A `run_result` is encoded as an object of its attributes, which checks the result.
* Tracks: nothing.
* Side effects: none, apart from checking each `run_result` that it encodes.
* Errors: a value that has no JSON form, such as a function.
* Use `fs.write_json()` to write a file in kizz's stable form.

### `json.decode()`

`json.decode(text)` returns the Starlark value of JSON text.

* Parameters: `text`, a string, given positionally.
* Returns: `None`, a bool, a number, a string, a list or a dict.
* Tracks: nothing.
* Side effects: none.
* Errors: text that is not valid JSON.

## `print()`

`print(value, ..., debug=False)` prints its arguments as one line of the task's output.

* Parameters: any number of values, given positionally, and `debug`, by keyword only.
  Each value is converted as `str()` converts it, and they are joined with single spaces.
* Kizz splits the text at each newline, and gives each line a prefix: the task's name, else its heading,
  else its `kizz.md` and line, then `: `.
* A plain `print()` line is held with the task's run.
  `kizz build` shows it only with [`--verbose`](@/reference/command-line.md#v-verbose), when the run ends, before the task line,
  and in the block of a failing task; otherwise it is not shown.
  `kizz run` prints it at once, on standard output.
* It works in a task and while a module loads, with the prefix of the task that loads the module.
* The program runs in every pass, so its lines come again in every pass, also when every command is cached.
* Tracks: nothing; printed lines are not stored.
* Side effects: a held line, or output on kizz's standard output under `kizz run`.

```text
show: run_result(rc=0, signal=None, output="out\nerr\n", cached=False)
```

See the [Starlark specification][starlark-print] for the standard function.

### `debug`

Whether the line is printed at once, to find out why a script does not do what you expect.

* Type and default: a bool, `False` by default, given by keyword only; a value that is not a bool is a script error,
  and a positional `True` is one more value to print.
* What it does: with `True`, each line goes to kizz's standard error as soon as the call is reached, and is never held:
  in a build and under `kizz run`, in every pass, with or without `--verbose`, on a terminal or piped.
  It is not shown again under `--verbose` or in a failure block, and it is never part of standard output.
  Each line reads `<task>  <file>:<line>  pass N: <text>`: the task's name, else its heading, else its `kizz.md` and line;
  where the `print()` call is, in the `kizz.md` or in the module that holds it, relative to the current directory; and the pass,
  `pass 1` included, which is the only pass of `kizz run`.
* Step key: not part of it, and no stored record holds it; like any edit, writing or changing the argument changes the program text,
  and so the program hash.
* Tracks: nothing.
* Side effects: output on kizz's standard error.

```starlark
files = fs.glob("src/**/*.rs")
print(len(files), "sources", debug=True)
```

```text
lint  kizz.md:42  pass 1: 17 sources
lint  kizz.md:42  pass 2: 17 sources
```

## `gethostname()`

`gethostname()` returns the local machine's hostname
(from `/proc/sys/kernel/hostname`, with trailing whitespace trimmed) as a string.

* Parameters: none.
* Works both inside a task body and while loading a Starlark module.
* Useful for explicitly allowing the local host in a [`network`](@/reference/starlark.md#network) allow-list
  (for example, `network=[gethostname()]` or `network=["TCP:" + gethostname() + ":8080"]`).
* Tracks: nothing.
* Side effects: none.

```starlark
run("curl", "https://" + gethostname() + "/health", network=[gethostname()], expect=[0])
```

## `fail()`

`fail(value, ...)` fails the task.

* Parameters: any number of values, given positionally, joined with spaces into the message: strings as they are,
  other values as their `repr()`.
* The task fails at once.
  In a build, its lines say `FAIL`, and when the build ends its block shows the message, where it is and the Starlark stack,
  with no `command:` line:

```text
━━ FAIL Fail  kizz.md:27 ━━
error: fail: the version is 3 None
    --> kizz.md:28:1
     |
  28 | fail("the version is", 3, None)
     | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
     |
  Traceback (most recent call last):
    * kizz.md:28, in <module>
        fail("the version is", 3, None)
```

* While a module loads, it fails the task that loads the module.
* A failed task does not stop the build, and the commands that finished before the failure keep their cache entries.
* Tracks: nothing.
* Side effects: the task fails, and the build goes on with the other tasks.

See the [Starlark specification][starlark-fail] for the standard function.

## `load()`

`load("path/to/lib.star", "name", alias = "name")` imports names from a Starlark module file.
It is a statement of the language, which the [Starlark specification][starlark-load] describes.
The module is a local file, or a remote module that kizz fetches, when the target starts with a scheme and `://`.

* Each module is read and evaluated once per run of a task program, outside the task, with the same globals,
  and every `load` of the same module in that run shares it.
* Every module, local or remote, is read before the first statement of the block runs,
  so a module that cannot be loaded fails the task before the program does anything.
* A module may load other modules; a module that loads itself, directly or indirectly, fails the task.
* Tracks: the identity and the source of every module that the block loads, directly or indirectly,
  are part of the task program's hash, and so of every step key of the task.
  Editing a module, or loading it from another path or URL, gives every task that loads it other step keys,
  so each of their commands runs again unless a record under its new key is still valid, as one from an earlier version can be.
  The accesses of a module's top-level code, through `fs` and `env.read()`, are recorded against the task,
  apart from accesses to the run directory's `.kizz.json`,
  which is [never a dependency](@/reference/kizz-json.md#never-a-dependency).
* Side effects: those of the module's top-level code, such as files that `fs.write()` changes and lines that `print()` prints.
* Errors: a module that cannot be read or fetched, a module with a syntax error, a load cycle,
  a name that the module does not export, and an error of the module's top-level code, such as a call of `run()`,
  each fail the task.

```starlark
load("../build/common.star", "go_build")

env.inherit("PATH", "HOME")
go_build("./cmd/server", output="dist/server", version="1.0.0")
```

### Local modules

A target that does not start with a scheme and `://` is a local path, and `#` in it is part of the file name, as in `lib#1.star`.

* The path is relative to the directory of the file that holds the `load`: the task directory for the block,
  and the module's own directory for a local module.
  An absolute path stands for itself.
* The module's identity is its absolute path.
* Tracks: each module file, as a read of the task, or as a probe when it is missing.

### Remote modules

A target that starts with a scheme and `://`, a lower-case letter, then lower-case letters, digits, `+`, `.` or `-`,
is a remote module, which kizz fetches itself:

```starlark
load("github://owner/build-lib//rust/common.star?ref=v3#ttl=${LIB_TTL:-0}&on_failure=${LIB_ON_FAILURE:-fail}", "cargo_ignores")
load("https://example.com/kizz/lint.star", "lint")
load("git+https://git.example.com/team/build.git//lib/go.star?ref=main", "go_build")
```

* A remote module is one file.
  A `git+` or `s3` URL whose path ends in `/` names a tree,
  and loading it fails the task with a message that says that a module is one file.
  An `https` or `http` URL is always one file, a trailing `/` included.
* The module's identity is its *canonical URL*: the URL without its fragment,
  with the scheme and the host in lower case and `git://` written as `git+https://`.
  It holds no credential: a `git+ssh` URL keeps its user name, which is part of the address, and no password,
  and every other URL keeps no user name and no password.
  The canonical URL is what the cache keys the module by and what the task program's hash takes, with the module's source;
  the fragment is in neither.
* Credentials come from the URL as written and from the caller's environment,
  as the [environment reference](@/reference/environment.md) lists; they are never stored, printed, or part of any hash.
* Errors and the Starlark stack name a remote module as its canonical URL followed by the revision that was loaded,
  such as `github://owner/build-lib//rust/common.star?ref=v3 (revision 4f2c...)`, never with its fragment or a password.
* Tracks: the module is not a file of the project, so it is not recorded as an access of the task.
  Its content is in the fetch store of the cache, beside the other records.

When to check upstream:

* Once per build: the first load of a module in a build checks upstream, and every later load of it in the build,
  by any task and in any pass, uses that result.
  One build sees one snapshot of each module, and every file of one repository and `ref` in a build comes from one commit.
* With [`ttl`](@/reference/starlark.md#ttl), a module whose last successful check is recent enough is not checked.
* A `github` or `git+` URL whose `ref` is a full commit ID is immutable: once stored, it is never checked again.
  A branch or a tag is checked like any other URL.
* What a check compares, and what it downloads, depends on the scheme:
    * `https` and `http`: the server is asked with `If-None-Match` and `If-Modified-Since`,
      from the stored `ETag` and `Last-Modified`.
      A `304 Not Modified`, or the same `ETag` and `Last-Modified` as stored, counts as unchanged, and nothing is downloaded;
      anything else downloads the file again.
      From a server that sends neither header, kizz downloads the whole file on every check to compare its content,
      and the same content counts as unchanged.
    * `github`: the GitHub API is asked for the commit of the `ref`, with the stored `ETag`.
      The same commit counts as unchanged, and nothing is downloaded.
      Any other commit counts as changed, and the file is downloaded again, even when that commit left the file alone.
    * `git+`: `git` asks the remote for the commit of the `ref`, and the same commit counts as unchanged.
      For another commit, `git` fetches its commits and directories without any file content
      and compares the ID of the file at the path: the same ID counts as unchanged, and the file is not downloaded;
      another ID downloads the file.
    * `s3`: the object is asked for with `If-None-Match` and the stored `ETag`.
      A `304 Not Modified`, or the same `ETag` as stored, counts as unchanged, and nothing is downloaded;
      anything else downloads the object again.
* A download whose content is the stored one changes nothing else: no notice is printed, and the task program's hash,
  and so its commands, stay as they were.
* Under [`--offline`](@/reference/command-line.md#offline), no module is checked and `ttl` is ignored:
  a module in the fetch store loads from there,
  and a remote module that was never fetched on this machine fails the task with a message that names its URL and says
  that the build is offline.

When a remote module's content differs from what the previous build used, kizz warns, once per build,
however many tasks load the module.
A build holds the warning and counts it on one line among the [warnings](@/reference/command-line.md#warnings),
with the first task that loads the module:

```text
warning: 1 remote module that changed; first: kizz.md:3; details: kizz why kizz.md:3
```

With `--verbose`, the whole warning follows that line, and `kizz run` prints it at once:

```text
warning: the remote module `https://example.com/kizz/lint.star` changed since the previous build, from revision "v1" to revision "v2"
```

The commands of every task that loads the module run again, with the status `program changed`,
and the explanation of `kizz build --explain` and `kizz why` names the module:

```text
Lint  kizz.md:3  program changed  OK  2.1s
  step 1  go vet ./...  OK  2.1s
    ran because:
      the task program changed:
        module `https://example.com/kizz/lint.star`: from revision "v1" to "v2"
```

Relative loads inside a remote module resolve against the module's own location:

* For `github` and `git+` modules, inside the same repository, at the same `ref` and the same resolved commit,
  also when the branch moves in between.
  A path that leaves the repository's root fails the task.
  Reading a file at that commit is not a check of the `ref`.
  So when the loading module is fresh by its `ttl` at an older commit, the file is still read at that commit,
  and a load in the same build of any file of that repository and `ref` by its own URL, under a `ttl` that does not keep it fresh,
  checks the `ref` upstream as usual.
* Every file read at a commit is kept as the file at that full commit ID, which is immutable, so a later read at that commit,
  in this build or a later one, comes from the store without asking upstream.
  Two modules of one repository and `ref` that are fresh by their `ttl` at different commits each read the file at their own commit,
  and once both commits have been read, later builds in which nothing upstream changed and every `ttl` holds ask upstream nothing
  for it and print no notice.
* The stored copy of the file's own URL follows the most recent check:
  a read at the loading module's commit replaces it only when it is missing or was checked before the loading module was,
  and it then counts as checked when the loading module was,
  because a check of the file's own URL then would have found that commit; the notice is printed when its content changed.
  Otherwise, when the file's own URL was checked no earlier than the loading module, the copy is left alone:
  a load of the file by its own URL keeps the newer content and the time of its check, so its own `ttl` still applies,
  and no "module changed" notice is printed.
* For `https`, `http` and `s3` modules, relative to the URL's path; a path that leaves the root of the path fails the task.
* A module loaded by a relative path always takes the `ttl` and `on_failure` of the module that loads it.
  A relative path has no fragment: a `#` in it is part of the file name, as in a local path,
  so `load("b.star#ttl=0", ...)` loads the file `b.star#ttl=0` with the options of the module that holds the `load`.
* A remote module may load a relative path, or a full URL, which may have a fragment of its own.
  A local absolute path there fails the task.

### Schemes

| Form | Meaning |
| --- | --- |
| `https://host/path/file`, `http://host/path/file` | One file, whatever its path ends with. The URL, query included, is sent as written. |
| `github://owner/repo//path/in/repo?ref=<ref>` | One file of a GitHub repository, through the GitHub REST API. |
| `git+https://host/any/depth/repo.git//path/in/repo?ref=<ref>` | A file of a git repository over `https`, with the `git` program. |
| `git://...` | The same as `git+https://...`; it is not git's own unauthenticated protocol. |
| `git+ssh://git@host/org/repo.git//path?ref=<ref>` | A file of a git repository over ssh. |
| `git+file:///abs/path/repo.git//path?ref=<ref>` | A file of a local git repository. |
| `s3://bucket/key` | One S3 object. |

* `//` separates the repository from the path inside it, because a repository's URL can have any depth and a branch can hold `/`.
* `?ref=` is required on `github` and `git+` URLs, and is their only query parameter: there is no implicit default branch.
  It names a tag, a branch, a full `refs/...` name, or a full commit ID; a short name is tried as a tag first, then as a branch,
  as git does.
* An `s3` URL takes no query: percent-encode a `?` that is part of the key.
* An unknown scheme fails the task with the list of the schemes above.
* A file read through `github://` is never executable, because the GitHub API gives no file mode;
  `git+https://github.com/owner/repo.git//path?ref=<ref>` keeps the mode.
* The `git+` schemes need `git` on the caller's `PATH`; kizz runs it with the caller's environment, so ssh keys,
  credential helpers and git's own settings work, and it never stops to ask for a password or a host key:
  such a question fails the load instead.

### The URL fragment

The fragment of a remote `load` URL, after `#`, holds options for that load: `name=value` pairs separated by `&`.
The options are [`ttl`](@/reference/starlark.md#ttl) and [`on_failure`](@/reference/starlark.md#on-failure).
The fragment is never sent anywhere and is not part of the module's identity.

* A fragment that kizz cannot read fails the task with the file and line of the `load` and says what is expected: an empty fragment,
  an empty option, a pair without `=`, an unknown option, an option given twice, or a value that its option does not accept,
  which the message names with where the value came from.
* A value may use `${VAR}` and `${VAR:-default}`, the shell's forms: the default replaces a variable that is unset or empty.
  Only the braced forms expand, and a `$` without `{` is literal text.
* `${VAR}` takes its value from the caller's environment, the environment that kizz was started with, only: not from a `.env` file,
  and not from the task environment that `env.set()` changes.
* A variable that is unset or empty, written without `:-default`, gives the option its built-in default,
  as if the option were not given, and kizz warns, once per `load` statement per build;
  a build counts the warning on the line of fetch warnings among the [warnings](@/reference/command-line.md#warnings),
  and `--verbose` prints it whole:

```text
warning: kizz.md:4: the fragment option `ttl` of the load of `https://example.com/kizz/lint.star` uses `${LINT_TTL}`, which is unset or empty in the caller environment, so `ttl` takes its built-in default, 0; write `${LINT_TTL:-<value>}` to give it a default
```

This expansion exists only in the fragment of a `load` statement's URL.
It does not work anywhere else in the URL, where `${` is literal text, and not in functions, in task code, or in any other string;
there, read the caller's environment with [`env.caller()`](@/reference/starlark.md#env-caller).

Changing the fragment never changes the cache: the options decide when kizz checks upstream, as a command-line option would.
A literal fragment is still part of the block's text, so editing it runs the task's commands again like any other edit of the block;
a fragment that a variable changes runs nothing again.

### `ttl`

`ttl=<seconds>`, an integer of 0 or more; the default is 0.

* With 0, the module is checked once per build.
* With more than 0, a module whose last successful check is at most that many seconds old is not checked; the stored copy is used.
  A recorded time in the future counts as expired.
  A check that finds the module unchanged starts its age again.
* When the loads of one module by different task programs in one build give different values, the stricter one checks,
  and its result holds for the rest of the build.
  Within one task program, the module is fetched once: the first load of its URL, in the block or in a module, decides,
  and a later load of the same URL in that program, whatever its fragment, gets the same module and checks nothing.
* `ttl` is an option of the `load` only: kizz has no command-line option and no environment variable of its own for it.
  To set it from outside, write `ttl=${LIB_TTL:-0}` and set `LIB_TTL` in the caller's environment.

### `on_failure`

`on_failure=fail`, `warn` or `reuse`; the default is `fail`.
It says what a check does when upstream gives no answer.

* It applies only when the cache holds a copy of the module and upstream gave no answer: a connection, DNS, TLS or timeout error,
  an HTTP 5xx or 429, a rate-limit refusal, or a git transport failure.
* `fail` fails the task.
  `warn` uses the stored copy with a warning,
  such as ``warning: using the stored copy of `https://example.com/kizz/lint.star` because the check failed: ...``: in a build,
  it is held and counted on the line `fetch warnings` among the [warnings](@/reference/command-line.md#warnings),
  and `--verbose` prints it whole under that line; `kizz run` prints it at once and repeats it in the summary.
  `reuse` uses the stored copy and prints nothing.
* A definite answer fails the task whatever the option: not found, gone, access denied other than a rate limit,
  a `ref` that does not exist, or a path that is not in the repository.
* Without a stored copy, every failure fails the task.
* A failed check is remembered for the rest of the build and is not tried again in every pass.
  So under `fail`, a later load of the same module in the same build fails too,
  even one with a `ttl` under which its stored copy would be fresh.
* Other tasks still run: a task that fails to load a module fails alone.

## `fetch()`

```starlark
got = fetch(
    "https://example.com/schemas/v2/api.json",
    "build/schemas/",
    ttl=0,
    on_failure="fail",
    sha256=None,
    headers=None,
)
```

`fetch(url, to, ttl = 0, on_failure = "fail", sha256 = None, headers = None, match = None, vendor = False)` writes one file of a
remote source to `to`, or mirrors a tree into the directory `to`, and returns a
[`fetch_result`](@/reference/starlark.md#the-result-fetch-result).
Kizz fetches the content itself, keeps it in the fetch store of the cache, and writes the destination from there.

* Parameters: `url`, a string, and `to`, a string or a [`file`](#the-file-type), given positionally or by name;
  the others by name only.
* Where it works: in a task, and at the top level of a module while it loads,
  where the file belongs to the task that loads the module.
  While a module loads, `env.caller()` fails, so a `fetch()` there cannot take its `ttl` or `headers` from the caller's environment;
  call it from a function that the task calls instead.
  Files are fetched only in a build, under `kizz build` or `kizz run`, through the build's fetch cache.
* Returns: a `fetch_result`.
* Tracks: a write of the destination, whether or not its content changed, and a write of each parent directory that it created,
  as [`fs.write()`](@/reference/starlark.md#fs-write) does.
  `fetch()` is not a step: it has no step key, it is not traced, and it does not change the positions of the task's `run()` steps.
  A command that reads the file has it as an input like any other file,
  so the command runs again when the file changes and stays cached when it does not.
* Side effects: creates the missing parent directories, and replaces the destination when its content differs.
  Such a write is a change, which makes the task the file's last writer and gives the build another pass.
  A destination that is the run directory's `.kizz.json` fails the task at once, and nothing is written, because kizz owns that file
  ([never a dependency](@/reference/kizz-json.md#never-a-dependency)).
  A destination that already holds the content is not written, so it keeps its timestamps.
  A destination that is a symbolic link is written through the link to its target, as `fs.write()` writes,
  and a link whose target cannot be written fails the task, as it does for `fs.write()`.
* The source is checked upstream as the [rules of remote modules](@/reference/starlark.md#remote-modules) say: once per build,
  not within [`ttl`](@/reference/starlark.md#ttl-1), never again for an immutable source,
  and with the same comparison for each scheme.
  A destination that was deleted or edited in the project is written again from the store,
  with no request upstream when no check is due.
* Under [`--offline`](@/reference/command-line.md#offline), the source is never checked and `ttl` is ignored:
  a source in the store is written from there.
  A source that the store does not hold falls back to the destination, read-only, and nothing is recorded in the cache:
  an existing destination is used as it is, with a warning in kizz's warning style that it cannot be verified,
  and the result has `stale` set; with `sha256`, an existing destination whose hash matches is used with no warning,
  and one whose hash differs fails the task, naming both hashes; a missing destination fails the task.
  The next build without `--offline` checks the source and writes the destination as usual.
* The content is copied from the store in parts, never read whole into memory.
* Two `fetch()` calls in one build that write one file from different sources fail the later call,
  with a message that names both sources and both calls; the same source may write one file from any number of calls.
  A file inside a directory that a `fetch()` of the same build mirrors fails the later of the two calls,
  with a message that names both calls, as two overlapping mirrors do.
  Paths are compared with `.` and `..` collapsed, without following symbolic links, so `a/../b` and `b` are one file.
* A URL with a fragment, after `#`, fails the task with a message that points at the keyword arguments `ttl` and `on_failure`.
  The `${VAR}` expansion of a `load` URL's fragment does not exist in `fetch()`;
  read the caller's environment with [`env.caller()`](@/reference/starlark.md#env-caller).
* A tree, a `git+` or `s3` URL whose path ends in `/`, is mirrored into the directory `to`,
  as [Mirroring a tree](@/reference/starlark.md#mirroring-a-tree) says.
  An `https` or `http` URL is always one file, a trailing `/` included.
  A `git+` or `s3` URL without the trailing `/` whose upstream is a tree, or one with it whose upstream is a file,
  fails the task with a message that says to add or remove the trailing `/`.
* Errors: an argument that its parameter does not accept, which the message names with the value and what is accepted;
  a URL that kizz cannot use; a destination that cannot be named or written; and a check or a download that fails,
  as [`on_failure`](@/reference/starlark.md#on-failure-1) says.
  Each fails the task.

### `url`

The source, in one of the [schemes](@/reference/starlark.md#schemes) of remote modules.

* `https` and `http` URLs, their query included, are sent as written.
* A file read through `github://` is never executable, because the GitHub API gives no file mode;
  a `git+` file keeps its executable bit, which the destination takes.
  `https`, `http` and `s3` files are never executable.

### `to`

The destination, relative to the task directory unless absolute.

* A `to` that ends in `/` is a directory, and the file keeps its name: the last segment of the URL's path as written,
  percent-decoded; for `github` and `git+` URLs, the last segment of the path in the repository; for `s3`, of the key.
  A redirect target or a name that the server sends never names the file.
* A URL whose path has no last segment that can name a file, such as `https://example.com/`,
  `https://example.com` or `https://example.com/download/latest/`, fails with a message that asks for a file name.
* Any other `to` names the file, which renames it, and with it every `https` or `http` URL works.
  A `to` that names an existing directory without the trailing `/` fails the task.
* A `to` that ends in `/` fails the task when the file's path in it is an existing directory, which the message names as in the way.
* For a tree, `to` is the directory of the mirror, with or without a trailing `/`.
  Its path is compared with `.` and `..` collapsed, without following symbolic links.

### `ttl`

An integer of 0 or more seconds; the default is 0, which checks the source once per build.
With more than 0, a source whose last successful check is at most that many seconds old is not checked, and the stored copy is used.
It works as the [`ttl` of a `load`](@/reference/starlark.md#ttl) does,
and a value that is not an integer of 0 or more fails the task.

### `on_failure`

`"fail"`, the default, `"warn"` or `"reuse"`: what a check does when upstream gives no answer and the store holds a copy,
as the [`on_failure` of a `load`](@/reference/starlark.md#on-failure) says.
`warn` uses the stored copy with a warning, once per build: in a build,
held and counted on the line of fetch warnings among the [warnings](@/reference/command-line.md#warnings), and in `kizz run`,
at once and again in the summary; `reuse` prints nothing.
A failed check is remembered for the rest of the build, so under `"fail"` a later use of the same source in the build fails too,
even one whose `ttl` would keep the stored copy fresh.
Any other value fails the task.

### `sha256`

`None`, the default, or the SHA-256 hash of the content as 64 hexadecimal digits.

* Content with another hash fails the task with a message that names both hashes, and the destination is left as it was.
* A source with `sha256` is immutable: once the store holds content with that hash, it is never checked again, whatever `ttl` says.
* A value that is not 64 hexadecimal digits fails the task before any request.

### `headers`

`None`, the default, or a dict of strings: extra request headers, such as an authorization header read with `env.caller()`:

```starlark
fetch(
    "https://artifacts.example.com/team/tool.tar.gz",
    "build/tool.tar.gz",
    headers={"Authorization": "Bearer " + env.caller("ARTIFACTS_TOKEN")},
)
```

* Only for `https` and `http` URLs; on any other scheme, `headers` fails the task with a message that says so.
* The headers go to the URL's own origin only: a redirect to another origin, another scheme, host or port, is followed without them.
* Their values are never stored, printed, shown in an error or in the result, or part of any hash or of the source's identity.
* A value that is not a dict of strings fails the task, with a message that names the types and no value.

### `match`

`None`, the default, or a list of patterns that select the files of a tree to mirror.

```starlark
fetch(
    "git+https://git.example.com/org/arch.git//docs/?ref=main",
    "vendor/arch-docs/",
    match=["**/*.md", "**/*.svg"],
)
```

* The patterns have the forms of [`ignore`](@/reference/starlark.md#ignore): a literal path, a glob,
  or a regular expression after `re:`.
  They are anchored at the root of the fetched tree and matched against each file's path relative to it,
  which is also what a `re:` pattern sees, such as `re:^img/.*\.svg$`.
  `*` and `?` stay within one path component, and `**` crosses components, so `*.md` takes only the files at the root.
* A file that matches no pattern is skipped, which is not a failure, and its content is never downloaded.
* `None`, or no `match`, takes every file; an empty list fails the task.
* A pattern that is absolute or starts with `~/` fails the task, because patterns are relative to the fetched tree;
  a malformed glob or regular expression fails it with the pattern error of `ignore`.
* `match` on a single-file source fails the task, and so does a `match` that is not a list of strings.

### `vendor`

`False`, the default, or `True`: keep the record of a tree's mirror in the file `.kizz.vendor` in the mirror's directory,
for a mirror that the project commits, as [Vendoring](@/reference/starlark.md#vendoring) says.

* `vendor` is for trees only: `vendor=True` on a single-file source fails the task before any request.
* A value that is not a bool fails the task.

### Mirroring a tree

A tree's files are mirrored into the directory `to`: the directory holds exactly the files of the tree that pass `match`.

* A missing directory is created, and a `to` that exists as a file fails the task.
* The whole plan is computed and checked before anything is written, on every call, not only when upstream changed.
  Each file in the directory gets the action of this table, where a recorded file is one that an earlier fetch wrote,
  as the mirror's record says: the cache's record, or `.kizz.vendor` for a [vendored](@/reference/starlark.md#vendoring) mirror:

| File in the destination | Recorded by an earlier fetch | No record |
| --- | --- | --- |
| Same content as upstream | Nothing to do | Adopt it into the record |
| In upstream, content differs | Overwrite, with a warning if it was edited locally since it was fetched | Overwrite |
| Not in upstream, or filtered out | Delete | Stop and complain |
| Recorded file is missing locally | Restore | n/a |

* A recorded file was edited locally when its content differs from what the fetch wrote.
  Overwriting it prints a warning that names it: in a build,
  held and counted on the line of fetch warnings among the [warnings](@/reference/command-line.md#warnings), and in `kizz run`,
  at once and again in the summary.
* When the mirror would have to delete a file that no fetch wrote, the task fails at that call, nothing is written or deleted,
  and the message names every such file.
  Other tasks still run.
  Move or remove the files, and the next build mirrors the tree.
* Deletions are recorded as writes and are changes, as written files are,
  so the task is the last writer of what it wrote and removed, and a pass that changed the mirror does work.
  A mirror that would write or remove the run directory's `.kizz.json` fails the task at that file, because kizz owns it
  ([never a dependency](@/reference/kizz-json.md#never-a-dependency)).
  The record of the mirror is written before the first change and again after the files,
  and a call that fails part way stores what it did, so the record names every file and directory that kizz wrote;
  after a call that was interrupted, with kizz stopped or killed, it may also name files that the call was about to write.
  The next build neither stops on a file that the failed call wrote nor leaves behind a directory that it created,
  and a file the interrupted call had not yet overwritten keeps its recorded hash, so it draws no warning of a local edit.
* The record survives kizz being interrupted or killed.
  After a power loss or an operating-system crash, the record of the last call may be lost,
  and the next build then treats that call's files as the "No record" column says:
  it adopts the files that hold upstream's content and stops on any other file.
* Each file is written to a temporary file beside it, named `.<name>.kizz-fetch.<pid>.<n>`, which is then renamed over it.
  Such a temporary file that a killed kizz left, in a mirror's directory or beside the destination of a single-file `fetch()`,
  is removed by the next call before it looks for files that no fetch wrote, with no warning;
  one that the running kizz is writing is left alone.
  A file whose name only resembles that form is a file that no fetch wrote.
* The paths in the cache's records, of the tree's entries and of the mirror's files and directories,
  are checked by the same rules as the paths of a new listing before anything is written or deleted,
  so a damaged cache cannot make a mirror write or delete outside its directory; such a path fails the task and is named.
* A directory that the fetch created is removed when its last fetched file is gone.
  A directory that existed before, or that still holds a fetched file, is kept, and so is the mirror's own directory.
* When upstream turns a directory into a file,
  a directory that the fetch created and that holds only fetched files and directories the fetch created is removed
  and the file is written.
  A directory that existed before the fetch, or that holds anything else, fails the task before anything is written,
  with a message that names it.
* A symbolic link, or another file that is not a regular file, at a path that the mirror writes is replaced by the file,
  never written through, unlike the destination of a single-file `fetch()`.
  A symbolic link elsewhere in the directory, a link to a directory included, is a file that no fetch wrote,
  so the mirror stops on it, and nothing is ever written or deleted through it.
* A changed `match` or `ref` continues the same mirror: files that no longer belong are deleted, new ones written,
  and the record names the new source.
* A mirror inside another mirror's directory, or holding one, fails the task with a message that names both:
  another call of the same build, with its call site, or a mirror that an earlier build recorded.
  Two calls of one build that mirror different sources into one directory fail the later call;
  one source may be mirrored into one directory by any number of calls.
  A single-file `fetch()` into a directory that the same build mirrors fails the later of the two calls, naming both.
  A single file that `fetch()` writes into a directory that an earlier build mirrored is a file that no fetch of the mirror wrote,
  so the mirror's next call stops on it.
* A symbolic link or a git submodule that passes `match` fails the task, with a message that names each and its kind;
  leave them out with `match`.
  A `git+` file's executable bit is kept, and a change of that bit alone is applied.
  An entry path with a `.` or `..` component, an absolute path, an empty segment, a NUL,
  a newline or a backslash fails the task before anything is written.
* The tree's check is the git tree ID at the path, or the S3 listing; listing a tree downloads no file content.
  Content is downloaded only for a file that passes `match` and is not in the store yet, all at once,
  so after one upstream file changes only that file is downloaded.
* A file of the mirror that was deleted is written again from the store, with no request upstream when no check is due.
* Under [`--offline`](@/reference/command-line.md#offline), the tree is never checked: a tree in the store is mirrored from there,
  by the same table.
  A tree that the store does not hold leaves an existing directory as it is, with one warning that it cannot be verified,
  and records nothing, so the next build without `--offline` applies the table with no record:
  files with upstream's content are adopted, others are overwritten, and a file that upstream does not have stops the task.
  A missing directory fails the task.
* `sha256` is for single files only, and fails the task with a tree.
* Keep mirrors out of Git, unless they are [vendored](@/reference/starlark.md#vendoring),
  and keep other files out of a mirrored directory.
  The record of a mirror that is not vendored lives in the cache, so with a new cache every file is in the "No record" column.

### Vendoring

`fetch(..., vendor=True)` keeps a mirror that the project commits.
Its record is the file `.kizz.vendor` in the mirror's directory, in place of the cache's record:
"a list of all files which should be in this vendored tree now, synced with the last vendor operation".

* `.kizz.vendor` has one line per file of the mirror: the 64 lowercase hexadecimal digits of the file's SHA-256 hash, two spaces,
  and the file's path relative to the directory.
  The lines are sorted by path in byte order, and the file ends with a newline.
  So `sha256sum --check .kizz.vendor`, run in the directory, verifies the tree.
* It holds no URL, no revision and no time, so it changes only when the vendored content changes.
  No path needs the escapes of `sha256sum`, because an entry path with a newline or a backslash fails the task.
* With `vendor=True` the file is the record and wins over the cache:
  the cache's record of the directory is neither read nor written.
  Without the file yet, every file is in the "No record" column: a file that holds upstream's content is adopted,
  and any other file stops the task; the file is then created.
* A recorded file is one that `.kizz.vendor` lists, and it was edited locally when its SHA-256 hash differs from the listed one.
  A directory that holds a listed file counts as created by the fetch, so it is removed when its last file is gone.
* The file is written after the tree's files, as they are written, and only when its content changes.
  An unchanged vendored tree keeps its timestamps and the file's, a moved `ref` that changes no selected file leaves the file alone,
  and a content change rewrites exactly the lines of the files that changed.
* `.kizz.vendor` in the directory's root is never mirrored, never deleted by the mirror, never matched by `match`,
  and never in `files`.
  An upstream file of that name at the root of the tree fails the task, and one deeper in the tree is an ordinary file.
* A malformed `.kizz.vendor` fails the task with a message that names the line: a hash that is not 64 lowercase hexadecimal digits,
  a separator other than two spaces, a path that the entry path rules reject, a path given twice, lines out of order,
  or a last line without a newline.
  Only the lowercase digits that kizz writes are read, so a hash with an uppercase digit is malformed,
  although `sha256sum --check` would accept it.
* A mirror without `vendor=True` that finds a `.kizz.vendor` in its root stops on it, as on any file that no fetch wrote,
  with a message that suggests `vendor=True`.
* Under [`--offline`](@/reference/command-line.md#offline), a vendored mirror with its `.kizz.vendor` is verified against the file,
  with or without the tree in the store, and nothing is written: each file that is missing, unlisted,
  or whose hash differs from the listed one gets a warning that names it, and a tree that matches gives none.
  Without `.kizz.vendor`, the rules of an offline mirror apply.
* Put a vendoring `fetch()` in a task with a name and no targets, run it with `kizz run <name>`, and commit the result,
  so that `kizz build` in CI never rewrites committed files.
  The [guide](@/guide/fetching.md#vendoring) shows how.

### The result, `fetch_result`

`fetch()` returns a value of the type `fetch_result`, which prints as
`fetch_result(path="/work/build/schemas/api.json", files=["api.json"], changed=True, revision="\"v2\"", checked=True, stale=False)`.
Any other attribute is an error.

#### `path`

The absolute path of the destination file, or of a tree's directory.

#### `files`

The names of the files written, sorted: for one file, a list of its name; for a tree,
the paths relative to the directory of every file that the mirror now holds, never `.kizz.vendor`.

#### `changed`

Whether this call created or changed the destination, such as the first fetch or a file restored after it was deleted; for a tree,
whether it created, changed or removed any file.

#### `revision`

The revision of the content: the commit ID for `github` and `git+` sources, the `ETag` for `https`, `http` and `s3`,
or `None` when the server gave none.

#### `checked`

Whether upstream was checked in this build, by this call or by an earlier use of the same source.
A source that was fresh by `ttl`, or immutable, was not checked.

#### `stale`

Whether the copy used was not verified upstream: a stored copy used after a check that failed under `"warn"` or `"reuse"`,
or under [`--offline`](@/reference/command-line.md#offline) a stored copy of a source that is not immutable,
an existing destination used without a stored copy and without `sha256`,
or a vendored tree whose `.kizz.vendor` a file does not match.
A vendored tree that matches its `.kizz.vendor` is checked against that file offline, and is not stale.
An immutable source in the store, and an offline destination that matches its `sha256`, are not stale.

[starlark-spec]: https://github.com/bazelbuild/starlark/blob/master/spec.md "The Starlark language specification"
[starlark-dialect]: https://docs.rs/starlark/0.14.2/starlark/syntax/struct.Dialect.html "Dialect, in the starlark crate"
[starlark-print]: https://github.com/bazelbuild/starlark/blob/master/spec.md#print "print, in the Starlark language specification"
[starlark-fail]: https://github.com/bazelbuild/starlark/blob/master/spec.md#fail "fail, in the Starlark language specification"
[starlark-load]: https://github.com/bazelbuild/starlark/blob/master/spec.md#load-statements "load, in the Starlark specification"
