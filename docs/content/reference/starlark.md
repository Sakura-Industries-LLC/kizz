+++
title = "Starlark API"
weight = 5
+++

This page documents every global, member, and function that kizz adds to Starlark—including its parameters,
tracked inputs and outputs, and side effects.
For the Markdown blocks that hold task programs,
see the [kizz.md format](@/reference/kizz-md.md) and [the kizz.md guide](@/guide/kizz-md.md).

## Overview

Task programs are written in Starlark, a small dialect of Python.
For the core language—its types, statements, operators,
and standard built-ins—see the [Starlark language specification][starlark-spec].
Kizz evaluates programs with the `starlark` crate
(version 0.14.2)
in its [extended dialect][starlark-dialect], which adds top-level `if` and `for` statements, keyword-only parameters after `*`,
and type annotations.

A *task program* consists of the task block's source plus every module it loads.
Kizz pads the block with leading blank lines before parsing so Starlark error line numbers match `kizz.md`.
Errors in a local module report its absolute path and line numbers;
errors in a [remote module](@/reference/starlark.md#remote-modules) report its canonical URL and loaded revision.

Kizz adds these globals to Starlark's standard built-ins:

* [`run()`](@/reference/starlark.md#run) executes a command and returns its result.
* [`env`](@/reference/starlark.md#env-1) reads the caller environment and manages the task environment.
* [`fs`](@/reference/starlark.md#fs) reads and writes files and JSON, and inspects the file system.
* [`fetch()`](@/reference/starlark.md#fetch) fetches a remote file or mirrors a remote tree into the project.
* [`task`](@/reference/starlark.md#task) describes the running task.
* [`json`](@/reference/starlark.md#json) encodes and decodes JSON (provided by the `starlark` crate).
* [`print()`](@/reference/starlark.md#print) prints a task-prefixed line,
  buffered during a build or written immediately to stderr with `debug = True`.

[`fail()`](@/reference/starlark.md#fail) and [`load()`](@/reference/starlark.md#load) are standard Starlark features;
their sections below document how they behave in kizz.
All other globals come from the `starlark` crate's standard environment (such as `len`, `sorted`, `getattr`, and `type`).

Starlark code runs in one of two contexts:

* **Inside a task**: the block runs from top to bottom on every pass of every build that selects the task,
  and once under `kizz run`.
  Every function on this page is available.
* **While loading a module**: each `load()` evaluates the module's top-level code once per task that loads it, outside the task.
  `fs`, `fetch()`, `env.read()`, `task`, `json`, `print()`, and `fail()` work at module load time.
  Calling `run()` or any other `env` function fails the task with an error such
  as `run() cannot be called while the module /path/lib.star is being loaded, outside any task`.
  Functions defined in a module and called from a task run in that task's context, so their `run()`, `env`,
  and `fs` calls belong to the task.

Every file access made by a task program—either in the task block or while loading a module—is recorded against the task,
except accesses to the run directory's `.kizz.json`, which is [never a dependency](@/reference/kizz-json.md#never-a-dependency).
Kizz uses these records to learn task ordering, report missing paths probed by a failed task, and populate `kizz run --output`.
They do not control command caching: each `run()` call has its own cache check.
Because the task program re-evaluates on every pass, its own reads always see current data.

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

Runs one command (a *step* of the task) and returns its result.
Commands are traced by default unless `untraced = True` is set.
Positional arguments specify the program and its arguments; all other parameters are optional keyword arguments.
A positional argument may be a list or tuple, which expands in place (see [`argv`](@/reference/starlark.md#argv)).
`run()` can only be called inside a task, not while loading a module.

Each call proceeds through six stages:

1. **Build specification**: kizz builds the step specification from the arguments and the current task environment.
2. **Compute step key**: kizz derives the *step key*—a BLAKE3 hash of the task program's hash,
   every parameter marked below as part of the step key, and the *occurrence number*
   (how many identical commands already ran earlier in the same task execution).
3. **Validate**: kizz validates `ignore` and `track` patterns,
   verifies that `PATH` is set in the step's environment when the program name is bare,
   and checks that any [`stdin`](@/reference/starlark.md#stdin) file is a readable regular file.
   If validation fails, the task fails immediately on every pass before starting anything,
   and the call does not count as an executed command.
   If the same step hit a tracer failure earlier in the same build, it fails again with that error without re-running.
4. **Check cache**: if a cached record exists for the step key and none of its recorded paths or named machine state changed,
   `run()` returns the cached exit status and output without running the command.
   Cache checks are skipped for `untraced` or `always` steps, all steps in `cache=never` or `interactive=true` tasks,
   and all steps under `kizz run --no-cache`, so those commands run fresh on every build or `kizz run`.
5. **Execute and trace**: on a cache miss, kizz resolves the program and runs it.
    * Unless `untraced = True`, kizz traces the command and records every path touched by its process tree
      (along with each path's state when the command exits),
      excluding paths matched by `ignore` and the run directory's `.kizz.json`
      ([never a dependency](@/reference/kizz-json.md#never-a-dependency)).
    * Unless `untraced = True` or [`network = True`](@/reference/starlark.md#network),
      kizz blocks any IPv4 or IPv6 network call not permitted by `network`
      (all calls when `network = False`, or calls outside the rules when a list is given).
      A denied call kills the command, stops the build, and does not write a step record.
    * Unless `untraced = True` or [`sockets = True`](@/reference/starlark.md#sockets),
      kizz soft-refuses (`ECONNREFUSED`) any Unix socket connection not permitted by `sockets` and not bound by the command itself;
      the command continues running.
    * On later passes of the same build, `untraced` steps, `always` steps,
      and steps in `cache=never` tasks reuse their earlier result from that build instead of re-running
      (`kizz run` only runs a single pass).
      Uncached results are also reused within the same build as long as no path they touched has changed.
      Reused results return with `cached = True`, and a command that failed to start fails again with the same error.
6. **Store and return**: kizz stores the step record under the step key and returns the result.

See the [caching guide](@/guide/caching.md) for how cache validation works and the [caching controls](@/guide/caching.md)
for every option that affects it.

Each step record stores the call parameters, expanded positional arguments, resolved program path, exit status, raw captured output,
touched paths and their states, machine state, network connections, refused Unix sockets, and unknown system calls.
Kizz uses this record to explain why a step re-ran and to render `kizz why`.

### `argv`

Positional arguments specifying the program followed by its arguments.
Each argument must be a string, or a list or tuple containing strings, lists, or tuples.

* **Type**: one or more positional arguments (strings, lists, or tuples), such as `run("go", "test", "./...")`.
  Lists and tuples flatten in place, in order, to any depth.
  Empty lists and tuples (`[]`, `()`) add nothing.
  Each string becomes one argument verbatim—kizz never splits on whitespace, and `""` passes an empty argument.
  The first string after expansion is the program.
  There is no default: a call that expands to zero strings
  (such as `run()`, `run([])`, or `run([], ())`) fails the task with `run() needs a program: run("program", "argument", ...)`.
* **Behavior**: kizz executes the program directly without a shell.
  For pipelines or redirects, chain separate steps instead
  (see [Prefer steps to inline shell scripts](@/guide/recommended-usage.md#prefer-steps-to-inline-shell-scripts)).
  Running a shell with an inline script (such as `run("sh", "-c", "...")`) fails the task
  unless [`inline_shell_reason`](@/reference/starlark.md#inline-shell-reason) is set.
  See [Program lookup](@/reference/starlark.md#program-lookup) for how the program is resolved.
* **Step key**: included word by word as expanded strings, so changing any argument changes the step key.
  Different groupings that expand to the same strings produce the same step:
  `run("echo", ["this", "is", "test"])` and `run(["echo", "this"], "is", "test")` both run `echo this is test`
  and share one step key and cache record at the same occurrence in the same task program.
  Two such calls in one task run are identical commands, so the second increments the occurrence number.
  Printed commands, explanations, `kizz why`, reports, and step records all use the expanded strings.
* **Tracks**: the arguments themselves (via the step key).
  When a program is resolved through `PATH`, every checked path is recorded as a dependency.
* **Side effects**: whatever the command does; kizz does not restrict its file system effects.

Lists let you construct commands dynamically instead of writing every argument literally.
For example, hold an optional flag in a list when needed and `[]` otherwise:

```starlark
release = ["--release"] if "release" in task.args else []
run("cargo", "build", "--locked", release, expect=[0])
```

Running `kizz run` with `release` executes `cargo build --locked --release`; without it, `cargo build --locked`.
Similarly, `run("cargo", "test", task.args)` forwards all `kizz run` arguments as individual arguments,
and runs `cargo test` when `task.args` is empty.
You can reuse the same list multiple times: with `opt = ["-v"]`, `run("tool", opt, "x", opt)` runs `tool -v x -v`.

Only strings, lists, and tuples are accepted; kizz never coerces other types to strings.
Passing any other value (such as an `int`, `bool`, `None`, `dict`, `range`, or `run_result`) fails the task with an error naming the
1-based positional argument, its index path, and its Starlark `type()`: for example,
`run(): argument 3 is of type int, not a string, list or tuple` for `run("head", "-n", 5)`, or
`run(): argument 2 at [1][0] is of type NoneType, not a string, list or tuple` for `run("p", ["a", [None]])`.
Use `str()` to convert numbers explicitly (e.g., `str(5)`).

A self-referential list or tuple fails the task where the cycle is encountered: for `a = ["x"]`, `a.append(a)`, and `run("p", a)`,
kizz fails with `run(): argument 2 at [1] is a list that contains itself` (or `tuple` for a tuple).

Expansion visits at most 1,000,000 values in total (counting every string, list, and tuple, including the positional arguments).
Exceeding this limit (such as `a = ["x"]` followed by 21 rounds of `a = [a, a]`) fails the task with
`run(): the arguments expand to more than 1000000 strings, lists and tuples`.

Arguments are checked in order, so `run([], 5)` reports the invalid type of argument 2 rather than a missing program.
If argument expansion fails, kizz does not start a command or write a step record.

### `stdin`

Standard input for the command: text, raw bytes, or a file.

* **Type and default**: `str`, `bytes`, [`file`](#the-file-type), or `None` (default).
  Any other type fails the task with an error naming the accepted types and the actual type,
  such as `run(): stdin must be a string, bytes or a file, not int`.
* **Behavior**:
    * `str`: piped to the command's stdin as UTF-8 bytes.
    * `bytes` (e.g., `b"\x00\xff"`): piped to stdin verbatim.
    * `file` (e.g., `stdin=fs.file("tmp/list.txt")`): opened read-only and attached directly as stdin without loading into memory.
      The path is resolved against the task directory (like all `fs` paths), not against [`cwd`](@/reference/starlark.md#cwd).
    * `None`: attaches `/dev/null` (or the terminal if [`interactive = True`](@/reference/starlark.md#interactive)).
    * `""` and `None` are distinct, as are a string and the equivalent `bytes`.
* **Errors**: if a `stdin` file is missing, is not a regular file, or cannot be read,
  the task fails before the cache check without starting the command: `run(): stdin file <path>: <reason>`
  (e.g., `run(): stdin file /work/tmp/list.txt: No such file or directory (os error 2)`).
  The call does not count as an executed command and does not write a step record.
* **Step key**: text and bytes are hashed by content, so changing their content changes the step key.
  A `file` is keyed by its kind and absolute path only (not its content), so editing the file preserves the step key.
  Text, bytes, and a file never share a step key, even with identical content.
* **Tracks**: text and bytes are tracked through the step key.
  A `file` is recorded as a read input with its state before the command starts,
  so modifying the file invalidates the cache and triggers a re-run.
  [`ignore`](@/reference/starlark.md#ignore) patterns apply to it like any other read path.
  An [`untraced`](@/reference/starlark.md#untraced) command receives the file the same way, without recording dependencies.
  The step record stores the text, bytes, or file path.
  Explanations report what changed—showing a file by path and bytes by length
  (e.g., `` `stdin` changed from text to the file `tmp/list.txt` ``); inline text is shown only with `--verbose`.
* **Side effects**: none.

### `env`

Per-command environment variable overrides applied on top of the task environment.

* **Type and default**: a `dict` mapping `str` to `str` or `None`, or `None` (default).
* **Behavior**: applies each entry to a copy of the task environment for this command only:
  a string sets the variable and `None` removes it.
  The task environment itself is unchanged for subsequent `run()` calls.
* **Step key**: the command's complete resulting environment is included in the step key, so adding, removing,
  or changing any variable passed to the command changes the step key.
* **Tracks**: every environment variable and value passed to the command (via the step key).
* **Side effects**: none.

Use the [`env`](@/reference/starlark.md#env-1) global to build the task environment, which starts empty.

### `cwd`

Working directory for the command.

* **Type and default**: `str`, [`file`](#the-file-type), or `None` (default: the task directory containing `kizz.md`).
* **Behavior**: relative paths resolve against the task directory; absolute paths are used as-is.
  Empty or relative `PATH` entries and program names containing `/` resolve against this directory.
* **Step key**: the absolute working directory is included in the step key,
  so running the same command in a different directory produces a different step key.
  Because steps use absolute paths, moving a project to a new directory changes step keys and re-runs commands
  unless the cache already has valid records for the new path.
* **Tracks**: the working directory (via the step key).
  The `filesystem` and `disk` entries of [`machine`](@/reference/starlark.md#machine) inspect the file system containing `cwd`.
* **Side effects**: none.
  If the directory does not exist, the command cannot start and the task fails.

### `capture`

Controls how the command's stdout and stderr are captured.

* **Type and default**: `"split"` (default) or `"merged"`.
  Any other value fails the task with an error naming the invalid value,
  such as `run(): capture must be "split" or "merged", not "both"`.
* **Behavior**: output is always captured unless [`interactive = True`](@/reference/starlark.md#interactive)
  (in which case the result's output fields are empty strings).
  With `"split"`, stdout and stderr are captured separately and exposed as `result.stdout` and `result.stderr`.
  With `"merged"`, both streams share one pipe to preserve exact write order and are exposed as `result.output`.
* **Step key**: included.
* **Tracks**: captured output is stored in the step record as raw bytes and replayed on cache hits.
* **Side effects**: none.

### `stream`

Controls whether command output is streamed live under `kizz run`.

* **Type and default**: `bool`, default `False`.
* **Behavior**: `kizz build` never streams command output live, regardless of `stream`;
  it shows captured output only under `--verbose` (after the step completes) or in a failing task's output block.
  `kizz run` always streams output live as if `stream = True`—writing stderr to kizz's stderr, and stdout
  (or merged output) to kizz's stdout—and replays cached output on a cache hit.
  Output is still captured and returned on `run_result` in all cases.
  Standard input remains `/dev/null` or `stdin`;
  use [`interactive`](@/reference/starlark.md#interactive) to connect the command to the terminal.
* **Step key**: excluded, because `stream` only affects display, not execution.
  Adding or removing `stream` preserves the step key as long as the program hash does not change.
* **Tracks**: nothing (the step record notes the setting).
* **Side effects**: writes to kizz's stdout and stderr under `kizz run`; none under `kizz build`.

### `interactive`

Gives this command direct access to the terminal inside a task marked [`interactive`](@/reference/kizz-md.md#interactive).

* **Type and default**: `bool`, default `False`.
* **Behavior**: when `True`, the command inherits kizz's stdin, stdout,
  and stderr directly from the terminal and nothing is captured.
  The command stays in kizz's process group and session so terminal signals reach it, just like `kizz execute`.
  Only `kizz run` can run an interactive task, and it verifies that stdin is a terminal before running the task program;
  otherwise the task fails immediately.
* **Errors**:
    * Calling `run(..., interactive=True)` in a task not marked `interactive` fails the task.
    * Combining `interactive=True` with `stdin` fails with
      `run(): interactive=True and stdin cannot be used together: an interactive command reads the terminal`.
    * `stream`, `always`, and `untraced` are accepted alongside `interactive=True` with no effect.
    * `env`, `cwd`, `expect`, `timestamps`, and `machine` work as usual.
    * `network`, `ignore`, and `track` behave as they do for [`untraced`](@/reference/starlark.md#untraced) commands.
* **Result**: `stdout` and `stderr` (for `capture="split"`) or `output` (for `capture="merged"`) are empty strings.
  `rc`, `signal`, and `expect` work as usual, and `cached` is `False`.
* **Step key**: included, so the same command with and without `interactive=True` has distinct step keys.
* **Tracks**: nothing.
  The command is untraced and never cached, and its record does not store paths or output.
* **Side effects**: those of the command, every time the `run()` call is reached.

Every command in a task marked `interactive` runs untraced and uncached
(as if `untraced=True` and `always=True`):
kizz skips cache checks, never reuses prior records
(even for identical commands earlier in the same run), and always sets `cached` to `False`.
Commands in an interactive task without `interactive=True` still receive `/dev/null`
(or `stdin`) instead of the terminal and capture output normally.
Because they are untraced, their network calls are not filtered and they do not need `network=True`.
See [Interactive tasks](@/guide/run.md#interactive-tasks) for a worked example
and [the `kizz run` reference](@/reference/command-line.md#interactive-tasks) for terminal checks and signal handling.

### `always`

Forces the command to run in every build that reaches it, bypassing the cache.

* **Type and default**: `bool`, default `False`.
* **Behavior**: when `True`, kizz skips the cache check and runs the command once per build when first reached.
  Later passes of the same build reuse that result (with `cached = True`) without re-running the command.
  Use `always = True` for commands with effects kizz cannot observe, such as uploads, downloads, or notifications.
  When a prior record exists for the step key, the explanation reason is "marked `always`".
  Otherwise, it gets the standard reason for an unrecorded step key: "never run",
  or what changed since the step at that position last ran.
* **Step key**: excluded.
* **Tracks**: full normal tracing—paths read and written are still recorded,
  so downstream steps that read files written by an `always` step stay cached if the file content is unchanged.
* **Side effects**: those of the command, once per build that reaches it.

Tasks marked [`cache=never`](@/reference/kizz-md.md#cache-never) and runs under `kizz run --no-cache` behave as
if every command had `always = True`.

### `untraced`

Runs a command without `ptrace` or seccomp-BPF—intended for commands that must use `ptrace` themselves
(such as kizz's own tracer tests), since Linux allows only one `ptrace` tracer per process.

* **Type and default**: `bool`, default `False`.
* **Behavior**: when `True`, disables `ptrace` and kizz's seccomp filter and runs the command once per build.
  Later passes of the same build reuse that result, while every new build runs it again regardless of other cache options.
  Output capture, `stdin`, environment, `cwd`, live streaming, and `expect` all still work.
  Every command in an [`interactive`](@/reference/starlark.md#interactive) task runs untraced whether
  or not `untraced = True` is set.
* **Step key**: included, so traced and untraced calls cannot share a cache entry.
* **Tracks**: only the engine's program lookup.
  No file inputs, writes, or child dependencies are observed.
  The stored record is marked incomplete, reports note that tracing was explicitly disabled, and the file hash cache is cleared.
* **Side effects**: those of the command, once per build, with no dependency-based ordering for its effects.
* **Network**: untraced commands are not filtered because no tracer inspects their syscalls.
  They can use the network freely without setting `network = True`, and their connections are not recorded.

Process management for untraced commands:

* The direct child determines the exit status and leads a private process group
  (except when [`interactive = True`](@/reference/starlark.md#interactive), where it shares kizz's standard streams, process group,
  and session).
* Forwarded signals and cancellation target that process group, escalating to `SIGKILL` after the normal grace period.
  Except for interactive commands, the direct child starts with the default `SIGINT` handler even if kizz inherited `SIG_IGN`,
  so cancellation interrupts reach it.
* Remaining processes in the group are killed when the direct child exits;
  commands must keep descendants in that group and wait for them before exiting.
* Only the direct child is configured to die if kizz terminates abruptly;
  other descendants may survive because group cleanup cannot run.
  Cancellation escalation kills both the original process group and the direct child even if it changed groups.
* After the direct child exits, stdin closes and output drains for at most one second (or until cancellation).
  Any output pipes still open are closed, and the report notes that output may be truncated.
* Explicitly disabling tracing does not emit an incomplete-trace warning, though reports record that tracing was disabled.
  Use `untraced = True` only when tracing prevents a command from working.

### `network`

Controls IPv4 and IPv6 network access for the command (for example, allowing a tool to download dependencies).
Kizz denies network access by default.

* **Type and default**: `False` (default), `True`, or a list or tuple of rule strings.
  Any other value—or any non-string element in a list or tuple—fails the `run()` call.

| Value | What the command may do | Checks |
| --- | --- | --- |
| `False` | No IPv4 or IPv6 connections; DNS queries receive `REFUSED`. | Every call; the first non-DNS call is denied. |
| A list of rules | Only the rule destinations (by protocol, address, and port) plus DNS lookups for rule hostnames. | Every call, against the step's live allow-list. |
| `True` | Any IPv4 or IPv6 traffic, except DNS to unlisted DNS servers and port 853; Unix sockets follow [`sockets`](#sockets). | None; kizz records connections and queried hostnames. |

* **With `False`**: kizz checks every IPv4 and IPv6 network call
  (`connect`, plus `sendto`, `sendmsg`, and `sendmmsg` with a destination address).
  Port-53 DNS lookups receive `REFUSED` and are recorded rather than killing the command
  (see [DNS lookups](#dns-lookups));
  only fail-closed checks and the [limits of the checks](#limits-of-the-checks) can deny a port-53 call.
  The first other network call is denied with `EACCES`:
  kizz kills the command's process tree immediately and stops the build with a failure block naming the step, command, program,
  protocol, address, port, and network rules (see [failures](@/reference/command-line.md#failures)).
  Denied runs are never cached.
  Loopback destinations (`127.0.0.1`, `::1`) are denied like any other IP.
  Kizz also fails closed—killing the process tree and stopping the build—on non-native syscalls
  (`int 0x80` or x32),
  sends to `AF_UNSPEC`, or any traced call whose destination or thread registers cannot be read
  (see [denials](@/reference/execute-report.md#denials)).
* **With a list**: the command may only reach destinations permitted by its rules (see [allow-lists](#allow-lists)).
  Any other call triggers the same denial, kill, build stop, and fail-closed behavior as `False`.
* **With `True`**: IPv4 and IPv6 traffic is unrestricted and kizz records connections for observation reports and `kizz why`,
  while still applying port-53 and port-853 handling as described under [DNS lookups](#dns-lookups).
* **Unix sockets**: `network` applies to IPv4 and IPv6 only in every mode; [`sockets`](#sockets) controls Unix sockets,
  including resolver service sockets (`systemd-resolved`, `nscd`; see [DNS lookups](#dns-lookups)).
* **Untraced commands**: commands with [`untraced = True`](@/reference/starlark.md#untraced)
  and all commands in an [`interactive`](@/reference/starlark.md#interactive) task are never filtered, do not need `network = True`,
  and skip allow-list DNS resolution.
* **Step key**: `network`, resolved rule addresses, DNS lookups, answers,
  and DNS servers are all excluded from step keys and cache checks.
  Changing them never invalidates cached steps, and cache hits perform no DNS lookups.
* **Tracks**: IPv4 and IPv6 socket destinations and queried hostnames
  (up to 1024 distinct names per command plus an overflow count;
  see [names looked up](@/reference/execute-report.md#names-looked-up)) appear in observation reports and `kizz why`.
  They are diagnostic records, never build dependencies.
  Unix sockets are tracked by [`sockets`](#sockets), not `network`.
* **Side effects**: commands with `True` or a rule list cache normally;
  pass `always = True` if a step must fetch fresh data on every build.
  Kizz's own network requests ([`fetch()`](@/reference/starlark.md#fetch), remote `load()`, and allow-list DNS lookups) are never
  restricted by `network`.
* **Limits**: see [Limits of the checks](#limits-of-the-checks).

```starlark
run("cargo", "fetch", "--locked", network=["index.crates.io", "static.crates.io"], expect=[0])
run("git", "fetch", "origin", network=["TCP:140.82.112.0/20:22", "TCP:[2a0a:a440::/29]:22"], expect=[0])
```

#### Allow-lists

Each rule has the form `[PROTO:]HOST[:PORT]`:

* `PROTO`: `TCP`, `UDP`, or `ANY` (case-insensitive; default `ANY`).
* `HOST`: an IPv4 address, an IPv6 address, a CIDR block, or a hostname.
  Enclose an IPv6 address or CIDR block in brackets when specifying a port; brackets are optional without a port.
* `PORT`: `1` to `65535` (default `443`).

| Rule | Means |
| --- | --- |
| `1.2.3.4` | `ANY:1.2.3.4:443` |
| `dogs.com` | `ANY:dogs.com:443` |
| `UDP:1.1.2.3:1234` | UDP to `1.1.2.3`, port 1234 |
| `TCP:[2001:db8::1]:22` | TCP to `2001:db8::1`, port 22 |
| `2001:db8::1` | `ANY:[2001:db8::1]:443` |
| `TCP:140.82.112.0/20:22` | TCP to any address in `140.82.112.0/20`, port 22 |
| `ANY:192.30.252.0/22` | any protocol to any address in `192.30.252.0/22`, port 443 |
| `UDP:[2a0a:a440::/29]:443` | UDP to any address in `2a0a:a440::/29`, port 443 |
| `2a0a:a440::/29` | `ANY:[2a0a:a440::/29]:443` |
| `UDP:8.8.8.8:53` | plain DNS to `8.8.8.8`, an allowed DNS server |

* **Protocol**: `TCP` allows only TCP (including MPTCP), blocking UDP to the same address and port.
  `UDP` allows only UDP.
  Any other socket protocol matches only `ANY`.
  Kizz determines the protocol from the socket itself.

* **Address**: IPv4-mapped IPv6 destinations (`::ffff:a.b.c.d`) match as their IPv4 address, and IPv6 scope IDs are ignored.
  Loopback addresses require explicit rules like any other address.
  Every rule targets a single port; there is no wildcard port.

* **CIDR blocks**: a block matches every address within it for the rule's protocol and port.
  Prefix lengths are `0`–`32` for IPv4 and `0`–`128` for IPv6
  (`/32` and `/128` match a single address; `/0` matches all addresses of that family on that port).
  CIDR blocks are never resolved via DNS and never enter the name cache.

* **Errors**: an invalid rule raises a Starlark error at `run()` quoting the rule and explaining the problem.
  Invalid rules include:
    * empty strings or rules without a host (such as `TCP:` or `:443`);
    * unknown protocols (such as `HTTP:example.com`);
    * wildcards (such as `*.example.com`) or hosts that are neither an IP address nor a valid hostname;
    * port `0` or non-numeric / out-of-range ports (above `65535`);
    * unbracketed IPv6 addresses or blocks with a port (such as `2001:db8:::22`), non-IPv6 text in brackets
      (such as `[1.2.3.4]:22`), missing closing brackets, or trailing text after `]`;
    * CIDR prefixes on hostnames, prefixes outside `0`–`32` (IPv4) or `0`–`128` (IPv6), blocks with host bits set
      (such as `140.82.112.1/20`, whose error suggests `140.82.112.0/20`),
      and IPv4-mapped IPv6 blocks (such as `::ffff:0:0/96`, whose error suggests the equivalent IPv4 block).

  Always bracket IPv6 addresses and blocks when adding a port.
  Without brackets, `2001:db8::1:22` parses as the IPv6 address `2001:db8::1:22` on port 443 rather than port 22,
  and `2a0a:a440::1/29:22` parses `29:22` as an invalid prefix length.
  Similarly, a rule like `localhost:abc` (all-letter prefix before a valid destination) is reported
  as an unknown protocol (`localhost`); use a numeric port such as `localhost:8080`.

* **DNS**: kizz answers every DNS query from the command itself
  (see [DNS lookups](#dns-lookups)); a rule list does not grant direct access to port 53 on any server.
    * `A` and `AAAA` queries for hostnames in the step's rules are answered from kizz's name cache regardless of
      which server the command queried, and the returned addresses are added to the step's live allow-list
      (with that rule's protocol and port) before the reply reaches the command.
    * Targets of `CNAME`, `HTTPS`, and `SVCB` aliases in those answers can also be queried and are handled the same way;
      `ipv4hint` and `ipv6hint` addresses from `HTTPS`/`SVCB` answers are added to the allow-list too.
    * Other record types (`TXT`, `MX`, `SRV`, etc.) for allowed hostnames are forwarded without adding addresses:
      to the server the command queried if it is an allowed DNS server, otherwise to the first nameserver in `/etc/resolv.conf` only
      (no failover to other nameservers; returns `SERVFAIL` if it does not respond within 5 seconds).
    * Queries for any other hostname receive `REFUSED` and are recorded
      (like probing a missing file); the command continues and the build does not stop.
    * Allowed DNS servers are the nameservers in `/etc/resolv.conf`,
      servers from [`--dns-server`](@/reference/command-line.md#dns-server) and `KIZZ_DNS_SERVERS`,
      and addresses explicitly allowed on port 53 for the query's protocol (such as `UDP:8.8.8.8:53`).
    * With an empty list (`network = []`), every DNS lookup receives `REFUSED`.
    * No rule can open port 853 (DNS over TLS or QUIC): kizz soft-refuses it in every mode.

* **glibc address probing**: `getaddrinfo` sorts resolved addresses by calling UDP `connect` on each
  (often to port 0), which sends no packets.
  Kizz allows UDP `connect` to port 0 for any address, and UDP `connect` to another port whenever any rule
  (of any protocol) allows that address (by hostname, IP, or CIDR block) and port.
  To ensure probe sockets can never send traffic, kizz permanently shuts down writing on the socket before `connect` runs;
  it remains unable to send even after a later `connect` to a rule-permitted destination.
  If kizz cannot shut it down, the call is denied as a socket not inspected.
  All other `connect` calls and all send calls require an exact rule match.

* **Per-step isolation**: each step has its own allow-list containing only the addresses for its own rules.
  Rules or DNS lookups from other steps grant nothing.

#### Names in rules

Kizz resolves hostnames in a step's rules right before the command starts, and only on a cache miss
(cache hits and untraced commands perform no lookups).
It queries the system resolver, the nameservers in `/etc/resolv.conf`, `/etc/hosts`,
and any servers configured via [`--dns-server`](@/reference/command-line.md#dns-server)
or [`KIZZ_DNS_SERVERS`](@/reference/environment.md#kizz-dns-servers) in parallel for both IPv4 and IPv6,
taking the union of all answers.
If no resolver returns an address for a hostname, the step fails before starting the command, reporting each unresolved hostname,
every resolver queried, and what each returned.
This is an ordinary step failure, not a denial, so the build continues with other tasks.

Resolved answers are stored in a shared in-memory name cache for the duration of the `kizz build` or `kizz run` invocation
and are never persisted to disk.
The cache only avoids redundant lookups; it never grants access to steps whose rules do not name that host.

* Each address keeps its DNS TTL, with a minimum floor of 30 seconds.
* When a step needs a hostname whose latest answer is older than half its shortest TTL, kizz refreshes it once;
  concurrent steps needing the same name wait for that lookup.
  Kizz never refreshes names in the background.
* Previously resolved addresses stay valid until their own TTLs expire,
  so a step's allow-list holds the union of all unexpired answers.
  If a refresh returns no addresses, existing unexpired addresses are kept.
* If a hostname has no unexpired addresses and its latest lookup failed,
  it stays unresolved for the rest of the invocation without retrying.
* A step's allow-list updates live while the command runs:
  addresses returned by kizz for the command's DNS queries for rule hostnames
  (and their `CNAME` aliases),
  along with any new addresses entering the name cache, are added to the allow-list and remain valid until the command finishes.
  The pre-warmed name cache still covers names that bypass plain DNS—such as `/etc/hosts`,
  [`gethostname()`](#gethostname) via `nss-myhostname`, mDNS, and DNS-over-HTTPS-only clients.

#### DNS lookups

<!-- rumdl-disable-next-line MD057 -->
![Diagram showing kizz intercepting port-53 DNS calls to a per-command loopback endpoint, soft-refusing port 853 and Unix sockets that sockets does not allow, and enforcing the live allow-list on all other IPv4 and IPv6 traffic](../../diagrams/dns-interception.png)

Kizz intercepts every plain-DNS query from a traced command in every `network` mode.
When a command starts, kizz binds a per-command loopback DNS endpoint on `127.0.0.1` and `[::1]` (UDP and TCP).
Every `connect`, `sendto`, `sendmsg`, or `sendmmsg` to port 53 is redirected to that endpoint,
and replies on unconnected sockets rewrite the source address back to the original destination server
so strict resolvers accept them.
Untraced commands are not intercepted.

* **With `False`**: every query receives `REFUSED` and is recorded.
  The command continues and the build emits a `step(s) with DNS lookups refused` [warning](@/reference/command-line.md#warnings).
  To observe what a command queries without blocking it, run [`kizz execute`](@/reference/command-line.md#kizz-execute).
* **With a list**: handled according to the step's [allow-lists](#allow-lists)
  (allowed hostnames and their aliases are answered from kizz's name cache and added to the live allow-list;
  unlisted names receive `REFUSED`).
* **With `True` (and `kizz execute`)**: queries are forwarded to the destination server if it is an allowed DNS server
  (a nameserver in `/etc/resolv.conf`, [`--dns-server`](@/reference/command-line.md#dns-server), or `KIZZ_DNS_SERVERS`),
  so tools like `dig @server` keep their expected view while kizz records the answers.
  Queries to any other server receive `REFUSED`.
* **Encrypted DNS**: in every mode (including `True`), TCP and UDP calls to port 853
  (DNS over TLS or QUIC) are soft-refused with `ECONNREFUSED` without killing the command, prompting fallback to plain DNS.
  DNS over HTTPS (port 443) is indistinguishable from regular HTTPS; its queries are not intercepted,
  so allow-list rules rely on kizz's pre-warmed name cache.
* **Resolver services**: builds do not special-case `systemd-resolved` (`/run/systemd/resolve/io.systemd.Resolve`) or `nscd`
  (`/run/nscd/socket`, or `/var/run/nscd/socket` as used by glibc).
  Under the default `sockets = False`, they are soft-refused with `ECONNREFUSED` like any other Unix socket,
  causing glibc to fall back to `/etc/hosts` and plain DNS.
  Allowing them via [`sockets`](#sockets) lets lookups bypass interception (relying on the pre-warmed name cache).
  The standard library provides [`resolver_sockets()`](@/stdlib/os-linux.md#resolver-sockets) for these patterns.
  [`kizz execute`](@/reference/command-line.md#kizz-execute) always refuses resolver sockets unconditionally.
* **IPv6 fallback**: port-53 calls to IPv6 nameservers are soft-refused when `::1` is unavailable,
  allowing the resolver to try its next server.
* **Reporting**: soft refusals appear in observation reports and under `--verbose`
  (see [soft refusals](@/reference/execute-report.md#soft-refusals)).
  DNS soft refusals are never persisted, whereas refused Unix sockets
  (including resolver sockets)
  are saved in the step record and listed by [`kizz why`](@/reference/command-line.md#kizz-why) (see [`sockets`](#sockets)).
  Each queried hostname is recorded once with its query count and either its returned addresses or `REFUSED` reason
  (up to 1024 distinct names per command; see [names looked up](@/reference/execute-report.md#names-looked-up)).
  Connections and denials annotate IPs with matching hostnames, such as `connect to TCP 140.82.112.3:443 (github.com)`.
  DNS queries are never part of step keys or cache checks.

#### Shared addresses

Enforcement operates on resolved IP addresses, protocols, and ports—never hostnames.
Allowing a site behind a shared CDN or shared hosting IP also permits other sites served on the same IP and port.
CIDR rules allow every address in the block, so prefer the narrowest blocks a service publishes.

#### Limits of the checks

* Kizz checks calls that specify a destination (`connect` and destination-addressed sends).
  Already-connected sockets (inherited or received over a Unix socket), `bind`, and `listen` are not filtered.
* Rotating DNS records and disagreeing resolvers do not cause false denials for plain-DNS tools,
  because kizz answers their queries from its own name cache.
  Tools that bypass port-53 interception (such as DNS-over-HTTPS-only clients) can still resolve an IP outside kizz's cache
  and be denied; allow the service's published CIDR blocks for those tools.
* Syscall checks run on entry before the kernel executes the call.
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
* A socket connected to port 53 connects to kizz's loopback endpoint,
  so `getpeername` reports the loopback endpoint rather than the original nameserver.
* Kizz inspects sockets via the thread-group leader's descriptor table.
  Under an allow-list, calls from a thread whose leader has exited
  (e.g. after `pthread_exit` on the main thread)
  or that uses a private descriptor table are denied fail-closed as `socket not inspected` (never a false allowance).
  Kizz does not currently use `PIDFD_THREAD`.

For working examples, see `kizz.md` and `build/common.star` in the kizz repository,
and the [standard library](@/guide/stdlib.md) for reusable network helpers.

### `sockets`

Controls Unix domain socket connections for the command (for example, an SSH agent or a local database socket).
Kizz soft-refuses them by default.

* **Type and default**: `False` (default), `True`, or a list or tuple of pattern strings.
  Any other value—or any non-string element in a list or tuple—fails the `run()` call.

| Value | What the command may do | Checks |
| --- | --- | --- |
| `False` | Only connect to sockets bound by its own process tree. | Every call; all other sockets are soft-refused. |
| A list of patterns | Only sockets matching a pattern, plus its own sockets. | Every call, against the patterns. |
| `True` | Any Unix socket. | None; kizz records connections. |

* **Behavior**: kizz checks every `connect`, `sendto`, `sendmsg`, and `sendmmsg` targeting a Unix socket
  (by filesystem path or abstract name) in every [`network`](#network) mode.
  Because `network` covers IPv4 and IPv6 only, `network = True` does not permit Unix sockets.
  Under `False` or a pattern list, any connection to a socket that is neither allowed nor owned by the command is soft-refused:
  the syscall returns `ECONNREFUSED`, the command is not killed, the build does not stop, and no denial occurs.
  A `sendmmsg` containing even one disallowed message is refused in its entirety.
  Checks run before the kernel executes the call,
  so connecting to a nonexistent or inactive path is also refused with `ECONNREFUSED`.
  Refused calls are not recorded as connections;
  they appear under `--verbose` and in observation reports
  as [soft refusals](@/reference/execute-report.md#soft-refusals) with kind `unix_socket`.
  Unlike other soft refusals (which are live-only),
  refused Unix sockets are persisted in the step record and shown by [`kizz why`](@/reference/command-line.md#kizz-why)—even
  for cached steps—along with the resolved path that a pattern would need to match.
  Neither refused nor allowed Unix socket calls emit warnings.
* **Patterns**:
    * Path patterns are globs matched against the fully resolved socket path within the command's root
      (relative paths resolve from the command's working directory,
      and every `..` and symlink—including the final component—is resolved first).
      For example, `sockets=["/tmp/**"]` does not match `/tmp/../run/docker.sock`,
      a symlink under `/tmp` pointing outside `/tmp` is refused, and a symlink outside `/tmp` pointing into `/tmp` is allowed.
    * Patterns must use the resolved path: if `/var/run` symlinks to `/run`, `["/var/run/x.sock"]` matches nothing,
      while `["/run/x.sock"]` matches both `/run/x.sock` and `/var/run/x.sock`.
    * Unresolvable paths (missing paths, unsearchable directories, or symlink loops) are soft-refused with `ECONNREFUSED` rather
      than failing with `ENOENT`.
    * `--verbose`, observation reports, and `kizz why` display the path the command used and, when different, its resolved path
      (e.g., `unix /tmp/link.sock (resolved to /run/s.sock)`).
    * Path glob syntax: `*` and `?` stay within one path component, `**` crosses components, `[...]` matches a character class,
      and `\` escapes the next character.
      Path patterns must start with `/`; `~` and environment variables are not expanded.
    * Abstract sockets use `@name`.
      The glob after `@` matches the printable representation kizz uses
      (non-printable ASCII bytes escaped as `\xNN`):
      `*`, `?`, and `[...]` work normally, `**` behaves like `*`, and `\` is a literal character.
    * Path patterns never match abstract names and abstract patterns never match paths.
      Non-UTF-8 socket paths never match any pattern and are only allowed by `sockets = True`.
    * An empty list (`sockets = []`) behaves like `False`.
    * Invalid patterns (empty strings, relative paths, bare `@`, or malformed globs such as an unclosed `[`) fail `run()` with a
      Starlark error quoting the pattern.
* **Command's own sockets**: sockets bound by any process in the command's process tree are always allowed in every mode—by path
  while that path still refers to the same socket file
  (same device and inode), or by abstract name within the same network namespace.
  A path rebound by another process (new inode) or bound by another step or external process is not considered the command's own.
  `bind` and `listen` are never refused.
* **Untraced commands**: commands with [`untraced = True`](@/reference/starlark.md#untraced)
  and all commands in an [`interactive`](@/reference/starlark.md#interactive) task are not checked.
* **Step key**: `sockets` and its patterns are excluded from step keys and cache checks and are never stored;
  changing them never invalidates cached steps.
* **Tracks**: connected or messaged Unix sockets appear in observation reports and `kizz why` as diagnostic records only,
  never build dependencies.
* **Side effects**: none; commands with `True` or a pattern list cache normally.
* **Limits**:
    * Inherited already-connected sockets, sockets received over a Unix socket, and `socketpair` are not checked.
    * Path resolution runs before the syscall;
      a symlink or directory swapped between kizz's check and the kernel's lookup can reach a different socket.
    * Calls whose destination kizz cannot read follow `network`: under `network = True` they run unchecked
      (as do 32-bit `int 0x80` and x32 socket calls);
      under `False` or a rule list they are denied as described in [`network`](#network).
    * As with IPv4/IPv6 sends, a concurrent thread can mutate the destination buffer between kizz's check and the kernel read,
      and kizz does not re-verify the peer after a Unix `connect`.
    * Own-socket edge cases: a socket file can be replaced between check and kernel lookup;
      a socket hard-linked or renamed over the path between `bind` and kizz's inspection
      (or a relative `bind` racing with `chdir`)
      can be recorded as owned; inode numbers can be reused after a socket is closed and unlinked;
      an abstract name stays owned for the rest of the run even after its socket closes; and auto-bound sockets
      (empty `bind` name) or inherited already-bound sockets are not treated as owned.

```starlark
run("git", "push", "origin", "main", network=["TCP:140.82.112.0/20:22"], sockets=["/run/user/*/ssh-agent.socket"], expect=[0])
```

The standard library's [`stdlib/os/linux.star`](@/stdlib/os-linux.md) provides ready-made patterns:
[`ssh_agent_sockets()`](@/stdlib/os-linux.md#ssh-agent-sockets) for SSH agents
and [`resolver_sockets()`](@/stdlib/os-linux.md#resolver-sockets) for name resolver services.

### `ignore`

Paths excluded from being recorded as dependencies of this step.

* **Type and default**: a list or tuple of pattern strings, empty by default.
* **Behavior**: after the command finishes, any touched path matching a pattern is omitted from the step record.
  When recording or checking a directory listing, kizz matches each entry by its full path and skips matching entries.
  Ignore only disposable state the command can rebuild on its own (such as a tool's incremental cache).
  Kizz counts ignored accesses and reports the count per step in `kizz why`.
  Kizz does not add any built-in ignore patterns.
  Separately from `ignore`, kizz always excludes accesses to the run directory's `.kizz.json` and counts them as ignored;
  no pattern can override this (see [the .kizz.json file](@/reference/kizz-json.md#never-a-dependency)).
* **Pattern syntax** (matched against normalized absolute paths):
    * `re:<regex>`: a Rust `regex` regular expression matching anywhere in the path unless anchored with `^` and `$`.
    * Any other pattern containing `*`, `?`, `[`, or `{`: a glob where `*` and `?` stay within one path component,
      `**` crosses components, `[...]` matches a character set, and `{a,b}` matches either alternative.
    * Any other pattern: an exact path match.
    * Relative paths and globs anchor at the task directory; absolute patterns are used as-is.
    * A leading `~/` expands to the caller's `HOME` directory (the absolute `HOME` kizz started with).
    * Paths are compared as normalized by the tracer, so `a/./b` and `a//b` match `a/b`.
* **Step key**: included verbatim, so changing a pattern changes the step key.
* **Tracks**: the patterns (via the step key) and the count of ignored accesses (in the step record).
* **Side effects**: none.
* **Errors**: an invalid glob, an invalid regex, or a `~/` pattern when `HOME` is unset or not absolute fails the task.
  Patterns are validated before the cache check on every call, without writing a step record on failure.

Use Starlark variables to share pattern lists across steps:

```starlark
GO_CACHE = ["~/.cache/go-build/**"]

run("go", "build", "./...", ignore=GO_CACHE, expect=[0])
```

### `track`

Paths under `/proc` or `/sys` (or symlinks resolving into them) whose contents should be tracked as step inputs.

* **Type and default**: a list or tuple of pattern strings, empty by default,
  using the same syntax as [`ignore`](@/reference/starlark.md#ignore).
* **Behavior**: kizz records accesses to `/proc` and `/sys`
  (unless excluded by `ignore`), but skips comparing them during cache checks because virtual kernel files change on every read.
  The same applies to symlinks leading into `/proc` or `/sys`
  (such as `/dev/stdin` or `/dev/fd/3`): the symlink targets along the chain are compared, but the final target is not.
  When a touched path matches a `track` pattern,
  kizz records its state—re-reading and hashing regular files—and re-reads and compares it during cache checks
  so changes trigger a re-run.
  Patterns match against the path the command used (such as `/dev/stdin`), not its symlink target.
* **Scope**: `track` has no effect on paths outside `/proc` and `/sys` (which are already compared) or on paths matched by `ignore`.
  Per-process paths like `/proc/self` and `/dev/stdin` refer to kizz itself during cache checks rather than the command,
  so tracking them is rarely useful.
* **Step key**: included verbatim.
* **Tracks**: the content and state of each matching path touched by the command under `/proc`, `/sys`, or leading there.
* **Side effects**: none.
* **Errors**: same as `ignore`.

```starlark
run("./configure", track=["/proc/cpuinfo"], expect=[0])
```

### `timestamps`

Controls whether timestamp changes alone invalidate a cached step.

* **Type and default**: `bool`, default `False`.
* **Behavior**: by default, a regular file the step read or executed is unchanged as long as its content hash matches,
  even if its mtime or ctime changed, and directory timestamps are ignored.
  With `timestamps = True`, a changed mtime or ctime on a regular file (read or executed) or on a directory
  (read, listed, or probed) invalidates the cache even when content is unchanged.
  A regular file that was only probed or written has no content hash, so all of its metadata
  (including timestamps)
  is always compared regardless of `timestamps`; a directory that was only written is never compared by timestamps.
  Use `timestamps = True` for archive tools like `tar` or `zip` that embed file timestamps in their output.
  Access times (`atime`) and symlink timestamps are never compared.
* **Step key**: included.
* **Tracks**: timestamps of paths used by the step (which are always stored in the step record).
* **Side effects**: none.

### `machine`

Machine state categories to include as cache inputs for this step.

* **Type and default**: a list or tuple of category names, empty by default.
* **Behavior**: kizz records the full machine state when a command starts.
  Any category listed in `machine` is compared against the recorded state
  (for the step's working directory)
  during cache checks; if any value differs, the step re-runs and the explanation shows the old and new values.
  A step key's machine state is checked at most once per build
  (and not after the step has already run in that build), so a continuously changing category triggers at most one run per build.
* **Categories**:
    * `kernel`: kernel release and version.
    * `limits`: all soft and hard resource limits (`rlimit`).
    * `affinity`: CPUs the command is allowed to run on.
    * `memory`: total and available system memory.
    * `filesystem`: type and mount flags of the file system containing `cwd`.
    * `disk`: total size and free space of that file system.
* **Volatility**: available memory and free disk space change on almost every build,
  so naming `memory` or `disk` will cause the step to re-run almost every time.
* **Step key**: included, sorted and deduplicated (order does not matter).
* **Tracks**: the named categories (all machine state is stored in the step record).
  `kizz why` shows the categories named by the step, and all categories under `--verbose`.
* **Side effects**: none.
* **Errors**: an unknown category fails the task with
  `run(): machine has no part "cpu"; the parts are kernel, limits, affinity, memory, filesystem and disk`.

Hostname, user credentials, umask, architecture, and CPU model are not per-step options—they form the global cache identity
(see [The cache identity](@/guide/caching.md#the-cache-identity)).

### `expect`

Exit codes considered acceptable; any other exit status fails the task.

* **Type and default**: `None` (default), or a list or tuple of integers.
* **Behavior**: with `None`, `run()` returns any exit status and leaves error handling to the Starlark program.
  With a list or tuple, the task fails if the command exits with a code not in the list or is killed by a signal.
  An empty list (`expect=[]`) rejects every exit status.
  This check also runs on cache hits, so a cached failure fails again.
* **Failure output**: when `expect` fails a task in a build,
  the task line shows `FAIL` and the failure block at the end shows the command, working directory, exit status
  (and accepted codes), captured output, and Starlark traceback:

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

  If the command was killed by a signal, `signal:` and the signal name appear instead of `exit:`.

* **Unchecked exits**: a step without `expect` that exits non-zero or by signal is *unchecked*
  unless the program inspects its result (see [Checking a result](@/reference/starlark.md#checking-a-result)).
* **Step key**: excluded, because `expect` affects how the program handles the result rather than what the command does.
* **Tracks**: nothing (the step record notes the setting).
* **Side effects**: none.

### `inline_shell_reason`

Documents why a step invokes a shell with an inline script (such as `run("sh", "-c", "...")`) instead of direct commands.

* **Type and default**: `None` (default), or a string with at least 20 characters after trimming whitespace.
  A shorter or whitespace-only string fails the task with a message reporting the minimum and actual length;
  a non-string value fails with a type error.

* **Behavior**:
    * Records the trimmed reason with the step.
      It is required whenever `run()` invokes a shell with an inline script.
      Provide it only when the step cannot be expressed as plain commands chained via files or `stdin`,
      or when doing so would be clearly worse
      (see [Prefer steps to inline shell scripts](@/guide/recommended-usage.md#prefer-steps-to-inline-shell-scripts)).
    * On calls that are not inline shell scripts, `inline_shell_reason` is accepted and ignored
      (not stored or listed), allowing helper functions to pass it through.
    * [`kizz why`](@/reference/command-line.md#kizz-why) displays the reason under the step's command,
      `kizz build --verbose` and `kizz run --verbose` print it when the step runs,
      and [`kizz why --inline-shell-reasons`](@/reference/command-line.md#inline-shell-reasons) lists every step with a reason
      for review.
    * Kizz inspects the expanded arguments and `stdin` of every `run()` call
      (including `interactive` and `untraced` calls) before lookup or execution.
      It recognizes `sh`, `bash`, `dash`, `zsh`, `ksh`, `mksh`, `ash`, and `fish`
      (at any path), plus `busybox sh` and `busybox ash`, even after a leading `env` with options and `NAME=value` assignments.
      A script is considered inline when passed via `-c`
      (alone or bundled like `-ec`; for `fish`, also `--command`, `-C`, and `--init-command`),
      or when `stdin` is text or bytes and the shell receives `-s` or no script file operand.
      Shells running a script file or reading a `file` from `stdin` are not flagged, nor are child shells spawned by another command
      (such as a `make` recipe running `sh -c`).
      This check is best-effort and catches common cases rather than being foolproof.
    * Omitting the reason on a flagged call fails the task at the call site without starting the command or writing a record:

    ```text
    error: run(): this call runs `sh` with an inline script given with `-c` and gives no inline_shell_reason. kizz steps replace inline shell scripts: one `run()` for each command, `stdin=` or files under `tmp/` in place of pipes and `>`, `cwd=` and `env=` in place of `cd` and `export`, and Starlark for conditions and loops, so that each step is cached and explained on its own. Rewrite this call as such steps; see https://sakura-industries-llc.github.io/kizz/guide/recommended-usage/#prefer-steps-to-inline-shell-scripts. Add `inline_shell_reason="..."` (at least 20 characters, saying why) to this `run()` only if the step cannot be expressed with those alternatives, or if expressing it that way would be clearly worse, such as when the shell itself is what a test checks.
    ```

* **Step key**: excluded, so changing only the reason does not directly change the step key.
  However, editing a literal reason in the task program still changes the program hash,
  re-running the step and updating the stored reason.
  A reason computed from external data (such as an environment variable) can become stale in a cached record.

* **Tracks**: nothing (the step record stores the reason).

* **Side effects**: none.

### Program lookup

* A bare program name (containing no `/`) is searched in the `PATH` of the command's environment
  (task environment plus per-command `env`).
  Kizz's own `PATH` is never used.
* If `PATH` is not set in that environment, a bare program name fails the task before the cache check without writing a record.
  The error explains that bare names resolve via the task environment's `PATH` and advises:
  "set it with `env.set("PATH", ...)` or inherit it with `env.inherit("PATH")`".
* Directories in `PATH` are searched in order, matching `execvp`.
  An empty `PATH` entry refers to `cwd`, and relative entries resolve against `cwd`.
* The first regular file with an execute bit set is selected.
* Every path checked during lookup is recorded as a step dependency, so adding a binary earlier in `PATH` invalidates the cache.
* Program names containing `/` skip `PATH` lookup and resolve directly against `cwd`.
* Program lookup runs only on a cache miss, never on a cache hit.

### Failures

The following errors fail the task at the `run()` call with a Starlark traceback:

* calling `run()` outside a task (at module load time);
* invalid positional arguments (wrong type, cyclic list/tuple, or expanding past 1,000,000 values;
  see [`argv`](@/reference/starlark.md#argv));
* missing program name, invalid `capture` mode, or unknown `machine` category;
* invoking an inline shell script without [`inline_shell_reason`](@/reference/starlark.md#inline-shell-reason)
  or with a reason shorter than 20 characters;
* an invalid `ignore` or `track` pattern;
* a bare program name when `PATH` is unset;
* a tracer failure;
* a program that is not found or not executable;
* any other failure to spawn the command;
* an exit status rejected by `expect`.

How kizz caches and reports these failures:

* **Not found / not executable**: recorded like a normal step with every checked `PATH` location,
  so it fails again from the cache until a checked location changes and re-runs once the program appears.
  The `error:` line in the failure block lists every checked path:

```text
error: run(): program `tool` was not found in the task environment's PATH; checked /opt/bin/tool, /opt/other/tool
```

* **Other spawn failures** (such as a nonexistent `cwd`): not cached across builds.
  Within the same build, the step only retries if a path it touched changes; the next build tries again.
* **Pre-flight errors** (missing `PATH` for a bare name, invalid patterns): fail before starting anything on every pass.
  Kizz does not print a step line or `run`/`cached` line; the task line shows the failure.
* **Tracer failures**: count as an executed command, write no record, and are not retried on later passes of the same build.
* **Prior steps**: commands that completed before a failure keep their cache entries.

Deeply nested Starlark values can overflow kizz's stack because Starlark's garbage collector copies nested values recursively
(for example, a list wrapped inside itself thousands of times can overflow between top-level statements).
Kizz catches the stack overflow, prints an error naming the task, removes the lock file, and exits with code 2:

```text
error: the program of task kizz.md:3 (Deep) overflowed the stack, so kizz stopped; its values are probably nested too deeply
```

The cache remains intact as left by the crash, and the next build runs normally.

### The result, `run_result`

`run()` returns a `run_result` value whose attributes depend on `capture`:

* `capture="split"`: `rc`, `signal`, `stdout`, `stderr`, `stdout_bytes`, `stderr_bytes`, and `cached`.
* `capture="merged"`: `rc`, `signal`, `output`, `output_bytes`, and `cached`.

Accessing an attribute unavailable in the active capture mode raises a Starlark error.

* `dir()`, `hasattr`, and `getattr` support all attributes, including the `*_bytes` attributes.
* Equality compares exit status, decoded output text (not raw bytes), and `cached`.
* `print()` and `str()` show all non-bytes attributes, e.g.:
  `run_result(rc=0, signal=None, stdout="out\n", stderr="err\n", cached=False)`.
* `json.encode()` and `fs.write_json()` serialize a `run_result` as a JSON object with the non-bytes attributes in that order, e.g.:
  `{"rc":0,"signal":null,"stdout":"out\n","stderr":"err\n","cached":false}`.
* A `run_result` lives only for the duration of its task run.

Reading attributes never records dependencies.
Reading `rc` or `signal` (directly or via `getattr`) marks the result as checked; reading `stdout`, `stderr`, `output`,
their `*_bytes` counterparts, or `cached` has no side effects and does not mark it checked.

Use `*_bytes` attributes to pipe binary output into another step's [`stdin`](@/reference/starlark.md#stdin) without UTF-8 lossy
replacement:

```starlark
archive = run("tar", "-c", "src", expect=[0])
run("gzip", "-9", stdin=archive.stdout_bytes, expect=[0])
```

#### `rc`

The exit code (`int`), or `None` if the command was killed by a signal.

#### `signal`

The terminating signal number (`int`), or `None` if the command exited normally.

#### `stdout`

Standard output (`str`, available with `capture="split"`), decoded as UTF-8 with invalid bytes replaced by U+FFFD.
The cache preserves raw bytes.

#### `stderr`

Standard error (`str`, available with `capture="split"`), decoded like `stdout`.

#### `output`

Merged stdout and stderr in write order (`str`, available with `capture="merged"`), decoded like `stdout`.

#### `stdout_bytes`

Raw captured standard output (`bytes`, available with `capture="split"`), preserved verbatim even for non-UTF-8 data.
Reading it does not mark the result checked, and JSON encoding omits it.

#### `stderr_bytes`

Raw captured standard error (`bytes`, available with `capture="split"`), like `stdout_bytes`.

#### `output_bytes`

Raw captured merged stdout and stderr in write order (`bytes`, available with `capture="merged"`), like `stdout_bytes`.

#### `cached`

`True` if kizz returned a stored result instead of executing the command
(either a cache hit or a result reused within the same build, such as an `always` step on a later pass); `False` otherwise.

### Checking a result

Without `expect`, a non-zero exit or terminating signal does not fail the task at `run()`, leaving the decision to your program.
A step's exit is *unchecked* if it exited non-zero or was killed by a signal, had no `expect` parameter,
and the program finished without checking the result.

A program checks a result by:

* reading `rc` or `signal` (directly or via `getattr`), or
* encoding the result with `json.encode()` or `fs.write_json()` (including inside a list or dict).

Calling `hasattr`, `dir()`, or `print()`, or reading `stdout`, `stderr`, `output`, `*_bytes`, or `cached` does not check it.
Cached results follow the same rules.

When a build settles, kizz warns about every unchecked exit from each task's latest run, naming the task, command, exit status,
and noting that neither `rc` nor `signal` was read.
In `kizz build`, these warnings are summarized on one line among the [warnings](@/reference/command-line.md#warnings)
before the final summary line, naming the first affected task:

```text
warning: 1 unchecked non-zero exit (--fail-unchecked fails it); first: kizz.md:3; details: kizz why kizz.md:3
```

Pass `--verbose` to print each full warning indented below that line.
`kizz run` prints the warning immediately after the run and repeats it in the summary.

Passing [`kizz build --fail-unchecked`](@/reference/command-line.md#fail-unchecked)
or `kizz run --fail-unchecked` turns unchecked exits into task failures.
In a build, the task's failure block lists each unchecked command with its working directory, `(unchecked)` exit status,
captured output, and an `error:` line naming the flag:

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

Reads the caller environment and dotenv files, and manages the task environment.

* **Caller environment**: the environment kizz started with, excluding variables whose name or value is not valid UTF-8.
  Only `env.caller()` and `env.inherit()` read it; `run()` never passes it through automatically.
* **Task environment**: starts empty on every run of a task program and is modified only by `env.*` functions.
  Each `run()` passes the current task environment to its command,
  with any per-command [`env`](@/reference/starlark.md#env) overrides applied.
* **Caching**: a command's full environment is part of its step key, so every variable passed to a command is tracked there.
  Reading the caller environment does not record an input on its own.
* **Module load time**: `env.read()` works while loading a module;
  all other `env` functions work only inside a task and otherwise fail with an error such
  as `env.set() cannot be called while the module /path/lib.star is being loaded, outside any task`.

```starlark
env.inherit("PATH", "HOME")
env.load_file(".env", defaults={"GOFLAGS": "-trimpath"}, required=False)
env.set("CGO_ENABLED", "0")
run("go", "build", "./...", env={"GOFLAGS": None}, expect=[0])
```

### `env.caller()`

`env.caller(name, default = None)` returns the value of `name` in the caller environment, or `default` if unset.

* **Parameters**: `name` (`str`, positional); `default` (any value, default `None`).
* **Returns**: `str`, or `default`.
* **Tracks**: nothing (a value passed to a command is tracked through that command's step key).
* **Side effects**: none; does not modify the task environment.

### `env.inherit()`

`env.inherit(name, ...)` copies the named variables from the caller environment into the task environment.

* **Parameters**: any number of variable names (`str`, positional).
* **Returns**: `None`.
* **Behavior**: skips names unset in the caller environment without removing existing variables from the task environment.
* **Tracks**: nothing at the call; each copied variable enters the step key of subsequent commands that receive it.
* **Side effects**: sets each copied variable in the task environment, overwriting any previous value.

### `env.load_file()`

`env.load_file(path, defaults = {}, required = True)` reads a dotenv file, fills in `defaults` for variables not set by the file,
merges the result into the task environment, and returns it.

* **Parameters**: `path` (`str` or [`file`](#the-file-type), positional, relative to the task directory unless absolute); `defaults`
  (`dict[str, str]`, default `{}`); `required` (`bool`, default `True`).
* **Returns**: a `dict` of the variables added (`defaults` overridden by the file's entries).
* **Precedence**: file entries override `defaults`, and both override existing task environment variables.
  When `required = False` and the file is missing, only `defaults` are applied.
* **Tracks**: the file as a task `read` (or `probe` if missing).
  Variables reach commands through the task environment and enter their step keys.
* **Side effects**: sets each returned variable in the task environment.
* **Errors**: missing file when `required = True`, unreadable file, dotenv syntax error, or a default with an empty name,
  `=` in the name, or a NUL byte in the name or value.
  Syntax errors report the file path and line number:

```text
  error: env.load_file(): /work/bad.env:2: expected NAME=value, a comment starting with #, or a blank line, not `not an assignment`
```

### `env.read()`

`env.read(path)` parses a dotenv file and returns its variables as a `dict` without modifying the task environment.

* **Parameters**: `path` (`str` or [`file`](#the-file-type), positional, relative to the task directory unless absolute).
* **Returns**: `dict[str, str]`.
* **Tracks**: the file as a task `read` (or `probe` if missing).
* **Side effects**: none.
* **Errors**: missing or unreadable file, or dotenv syntax error.
* **Module load time**: works while loading a module.

### `env.set()`

`env.set(name, value)` sets `name` to `value` in the task environment.

* **Parameters**: `name` and `value` (`str`, positional).
* **Returns**: `None`.
* **Tracks**: nothing at the call; the variable enters the step key of subsequent commands that receive it.
* **Side effects**: sets the variable, overwriting any previous value.
* **Errors**: empty name, `=` in the name, or a NUL byte in the name or value.

### `env.update()`

`env.update(values)` sets every entry from `values` in the task environment.

* **Parameters**: `values` (`dict[str, str]`, positional).
* **Returns**: `None`.
* **Tracks**: same as `env.set()`.
* **Side effects**: sets each variable, overwriting any previous value.
* **Errors**: same as `env.set()`.
  Validation is atomic: if any entry is invalid, nothing is set.

### `env.unset()`

`env.unset(name)` removes `name` from the task environment if present.

* **Parameters**: `name` (`str`, positional).
* **Returns**: `None`.
* **Tracks**: nothing at the call; the variable's absence is reflected in subsequent commands' step keys.
* **Side effects**: removes the variable.

### `env.get()`

`env.get(name, default = None)` returns the value of `name` in the task environment, or `default` if unset.

* **Parameters**: `name` (`str`, positional); `default` (any value, default `None`).
* **Returns**: `str`, or `default`.
* **Tracks**: nothing.
* **Side effects**: none.

### `env.dict()`

`env.dict()` returns a shallow copy of the task environment as a new `dict`.

* **Parameters**: none.
* **Returns**: `dict[str, str]`, sorted by key; mutating the returned dict does not affect the task environment.
* **Tracks**: nothing.
* **Side effects**: none.

### `env.clear()`

`env.clear()` removes all variables from the task environment.

* **Parameters**: none.
* **Returns**: `None`.
* **Tracks**: nothing at the call; subsequent commands receive an empty environment (reflected in their step keys).
* **Side effects**: clears the task environment.

### Dotenv files

`env.load_file()` and `env.read()` parse the same dotenv format:

* One assignment per line: `NAME=value`, optionally prefixed by `export` followed by a space or tab.
* Blank lines and lines whose first non-whitespace character is `#` are ignored.
* Names start with an ASCII letter or `_`, followed by ASCII letters, digits, or `_`, with no whitespace before `=`.
* Unquoted values take the rest of the line with surrounding whitespace trimmed; `#` inside an unquoted value is literal.
* Single-quoted values preserve all characters verbatim until the closing `'`.
* Double-quoted values support only `\n`, `\t`, `\"`, and `\\`.
* Only whitespace may follow a closing quote.
* `$` is literal—there is no `${VAR}` expansion (which would silently pull values from outside).
* Duplicate assignments in the same file use the last value.

Any other line fails the task with a syntax error naming the line number.
Invalid UTF-8 bytes are replaced before parsing.

## `fs`

Reads and writes files and inspects the file system.

* **Paths**: relative paths resolve against the task directory
  (even inside modules and at module load time); absolute paths are used as-is.
  Paths outside the project are permitted because kizz is not a sandbox.
* **Tracking**: every access is recorded against the task by kind: reading file contents is `read`,
  checking existence or hitting a missing path is `probe`, reading a directory is `list`, and writing is `write`.
  Accesses to the run directory's `.kizz.json` are excluded ([never a dependency](@/reference/kizz-json.md#never-a-dependency)).
* **Writes and change detection**:
    * Kizz writes a file only when its content actually differs, preserving timestamps on unchanged files.
    * A write that changes a file marks the task as that file's last writer
      (for task ordering in later builds) and triggers another confirming pass in `kizz build` (`kizz run` only runs one pass).
    * Writing, creating, or removing the run directory's `.kizz.json` via any `fs` function
      or `fetch()` fails the task immediately without writing anything, because kizz owns that file
      ([never a dependency](@/reference/kizz-json.md#never-a-dependency)).
    * Writing to a character or block device
      (such as `/dev/null` or `/dev/tty`)
      is recorded as a `write`, but does not update last-writer attribution or trigger another pass.
* **Encoding**: text is UTF-8; invalid UTF-8 bytes are replaced with U+FFFD.
* **Module load time**: every `fs` function works while loading a module.

### `fs.read()`

`fs.read(path)` reads and returns a file's text.

* **Parameters**: `path` (`str` or [`file`](#the-file-type), positional).
* **Returns**: `str` (with invalid UTF-8 replaced by U+FFFD).
* **Tracks**: `read` on the file, or `probe` if missing.
* **Side effects**: none.
* **Errors**: missing or unreadable file (such as a directory).

### `fs.write()`

`fs.write(path, text)` writes `text` to `path` (creating missing parent directories), unless the file already contains `text`.

* **Parameters**: `path` (`str` or [`file`](#the-file-type), positional) and `text` (`str`, positional).
* **Returns**: `None`.
* **Tracks**: `write` on the file (even when unchanged) and `write` on each parent directory created.
* **Side effects**: creates missing parent directories and overwrites the file when content differs.
  A changed write updates last-writer attribution and triggers another build pass unless the target is a device
  (see [`fs`](@/reference/starlark.md#fs)).
* **Errors**: directory or file cannot be created or written.
  Targeting the run directory's `.kizz.json`
  (by any path spelling, even when content matches)
  fails the task immediately without writing ([never a dependency](@/reference/kizz-json.md#never-a-dependency)).

### `fs.read_json()`

`fs.read_json(path)` parses a JSON file and returns the corresponding Starlark value.

* **Parameters**: `path` (`str` or [`file`](#the-file-type), positional).
* **Returns**: `None`, `bool`, `int` (for integers fitting in 64 bits), `float` (for other numbers), `str`, `list`, or `dict`.
* **Tracks**: `read` on the file, or `probe` if missing.
* **Side effects**: none.
* **Errors**: missing or unreadable file, invalid JSON, or an out-of-range number.

### `fs.write_json()`

`fs.write_json(path, value, indent = 2)` writes `value` as deterministic JSON, unless the file already contains that exact text.

* **Parameters**: `path` (`str` or [`file`](#the-file-type), positional), `value` (positional), and `indent`
  (`int >= 0`, default `2`).
* **Returns**: `None`.
* **Deterministic formatting**: object keys sorted by UTF-8 bytes,
  one element/member per line indented by `indent` spaces per level, `": "` between key and value,
  `[]` and `{}` for empty containers, and a trailing newline.
  Identical values always produce identical bytes, so unchanged data leaves the file untouched.
* **`run_result` values**: serialized as an object of their non-bytes attributes, which marks the result as checked.
* **Tracks**: `write` on the file (even when unchanged) and `write` on each parent directory created.
* **Side effects**: same as `fs.write()`.
* **Errors**: non-JSON-serializable value
  (such as a function),
  negative `indent`, non-writable path, or targeting the run directory's `.kizz.json`
  (even when content matches; see [never a dependency](@/reference/kizz-json.md#never-a-dependency)).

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

`fs.exists(path)` returns whether `path` exists, following symlinks.

* **Parameters**: `path` (`str` or [`file`](#the-file-type), positional).
* **Returns**: `bool` (returns `False` if the path cannot be checked, such as behind an unreadable directory).
* **Tracks**: `probe` on the path, recording its presence or absence for the task.
* **Side effects**: none.

### `fs.executable()`

`fs.executable(path)` returns whether `path` (following symlinks) is a regular file with an execute bit set.

* **Parameters**: `path` (`str` or [`file`](#the-file-type), positional).
* **Returns**: `bool`.
  Returns `True` for a regular file with any execute bit set (owner, group, or other).
  Returns `False` without failing for non-executable files, directories, missing paths, dangling symlinks, or uncheckable paths.
* **Tracks**: `probe` on the path, like [`fs.exists()`](@/reference/starlark.md#fs-exists).
  Because the task program re-evaluates on every pass, changes to file type or execute bits are seen on the next pass.
* **Side effects**: none.

```starlark
for dir in env.get("PATH", "").split(":"):
    if dir and fs.executable(dir + "/cargo"):
        print(dir + "/cargo")
        break
```

### `fs.list()`

`fs.list(path = ".")` returns the sorted entry names in a directory.

* **Parameters**: `path` (`str` or [`file`](#the-file-type), positional, default `"."`—the task directory).
* **Returns**: sorted `list[str]` of entry names (excluding `.` and `..`, including hidden files, with invalid UTF-8 replaced).
* **Tracks**: `list` on the directory, or `probe` if missing.
* **Side effects**: none.
* **Errors**: missing or unreadable directory.

### `fs.glob()`

`fs.glob(pattern)` returns the sorted paths matching a glob pattern.

* **Parameters**: `pattern` (`str`, positional).
* **Returns**: sorted `list[str]` of matching paths, each prefixed with the pattern's static leading directories.
* **Matching rules**:
    * The pattern splits at the first component containing a glob character (`*`, `?`, `[`, `]`, `{`, `}`, or `\`).
      Preceding components define the starting directory
      (relative to the task directory unless absolute); the remainder matches paths below it.
    * `*`, `?`, `[...]`, and `{a,b}` stay within one component; `**` matches any number of components;
      `\` escapes the next character.
      Dotfiles match like any other entry.
    * Matches both files and directories.
      Follows symlinks to directories while avoiding symlink cycles.
    * A pattern with no glob characters checks that single path and returns `[pattern]` if it exists.
    * A missing starting directory returns `[]`.
* **Tracks**: `list` on every directory searched and `probe` on every missing one
  (or `probe` on the single path when there are no glob characters).
* **Side effects**: none.
* **Errors**: empty or invalid pattern, or an unreadable directory.

```starlark
for manifest in fs.glob("services/*/package.json"):
    print(manifest)
```

### `fs.file()`

`fs.file(path)` wraps a path in a [`file`](#the-file-type) value.

* **Parameters**: `path` (`str` or `file`, positional).
* **Returns**: a `file` whose `.path` is `path` as given (or an equal `file` if passed a `file`).
* **Tracks**: nothing; the path is not read or checked and does not need to exist.
* **Side effects**: none.
* **Errors**: wrong argument count (must be exactly one) or a value that is neither `str` nor `file`.

```starlark
source = fs.file("data/input.txt")
print(source.path)
```

### The `file` type

A `file` value distinguishes a file path from plain text when passed to a parameter that accepts both.
Create one with `fs.file()`.

* `f.path`: the path as written (relative to the task directory unless absolute, like all `fs` paths).
* `str(f)` returns the path; `repr(f)` returns `fs.file("...")`.
* Two `file` values are equal if their paths are equal, and `file` values can be used as dict keys.
  A `file` is never equal to a `str`.
* `json.encode()` and `fs.write_json()` serialize a `file` as its path string.
* Accepted anywhere a path parameter is expected: [`fs.read()`](@/reference/starlark.md#fs-read),
  [`fs.write()`](@/reference/starlark.md#fs-write), [`fs.read_json()`](@/reference/starlark.md#fs-read-json),
  [`fs.write_json()`](@/reference/starlark.md#fs-write-json), [`fs.exists()`](@/reference/starlark.md#fs-exists),
  [`fs.executable()`](@/reference/starlark.md#fs-executable), [`fs.list()`](@/reference/starlark.md#fs-list),
  [`fs.file()`](@/reference/starlark.md#fs-file), [`env.load_file()`](@/reference/starlark.md#env-load-file),
  [`env.read()`](@/reference/starlark.md#env-read), [`fetch()`'s `to`](#to), and [`run()`'s `cwd`](#cwd).
  Passing any other type fails the task with a message naming the function and requiring "a string or a file".
  [`run()`'s `stdin`](#stdin) also accepts a `file`, where it streams the file's contents rather than passing the path as text.
* Not accepted for non-path parameters: `fs.glob()` patterns, `ignore` and `track` patterns, `load()` targets, URLs,
  and `run()` positional arguments (which accept only strings, lists, and tuples).
* A `file` exists only while its task runs and is never persisted.

## `task`

Describes the running task via read-only attributes (not functions).
`task` is also available while loading a module, where it describes the task that is loading the module.

None of `task`'s attributes enter the task program's hash;
they affect a step key only if the program passes their values to a command.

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

Because `run()` flattens lists in place, `run("cargo", "test", task.args)` passes every argument to the command as its own argument,
and adds nothing when `task.args` is empty.

## `json`

The `json` module from the `starlark` crate, exposed as a global.
It works inside tasks and at module load time, tracks nothing,
and has no side effects beyond marking any encoded `run_result` as checked.

### `json.encode()`

`json.encode(value)` returns compact JSON text for `value`.

* **Parameters**: `value` (any JSON-serializable value, positional).
* **Returns**: `str` (preserving dict key order).
* **`run_result` values**: encoded as an object of their non-bytes attributes, which marks the result as checked.
* **Tracks**: nothing.
* **Side effects**: marks any encoded `run_result` as checked; otherwise none.
* **Errors**: values without a JSON representation (such as functions).
* Use `fs.write_json()` when writing files in kizz's deterministic JSON format.

### `json.decode()`

`json.decode(text)` parses JSON text into a Starlark value.

* **Parameters**: `text` (`str`, positional).
* **Returns**: `None`, `bool`, `int`/`float`, `str`, `list`, or `dict`.
* **Tracks**: nothing.
* **Side effects**: none.
* **Errors**: invalid JSON text.

## `print()`

`print(value, ..., debug=False)` prints its arguments as one task-prefixed line.

* **Parameters**: any number of positional values, plus keyword-only `debug`.
  Each value is converted with `str()` and joined with single spaces.
* **Prefix**: kizz splits multi-line output on newlines and prefixes each line with the task's name
  (falling back to its heading, or its `kizz.md` path and line) followed by `: `.
* **Buffering**: plain `print()` lines are buffered during `kizz build`
  and displayed only under [`--verbose`](@/reference/command-line.md#v-verbose)
  (when the task finishes, before the task line) or in a failing task's output block.
  `kizz run` prints them immediately to stdout.
* **Module load time**: works inside tasks and while loading modules (using the loading task's prefix).
* **Passes**: because the task program re-evaluates on every pass, `print()` runs on every pass even when all commands are cached.
* **Tracks**: nothing; printed lines are never persisted.
* **Side effects**: buffers output in `kizz build`, or writes to stdout in `kizz run`.

```text
show: run_result(rc=0, signal=None, output="out\nerr\n", cached=False)
```

See the [Starlark specification][starlark-print] for the standard function.

### `debug`

Prints immediately to stderr for debugging task scripts.

* **Type and default**: keyword-only `bool`, default `False`.
  Passing a non-bool value is a script error; passing a positional `True` simply prints `"True"` as another value.
* **Behavior**: with `debug=True`, each line writes immediately to kizz's stderr without buffering—in both `kizz build`
  and `kizz run`, on every pass, with or without `--verbose`, whether interactive or piped.
  It is never repeated under `--verbose` or in failure blocks, and never written to stdout.
  Each line is formatted as `<task>  <file>:<line>  pass N: <text>`: the task identifier
  (name, heading, or `kizz.md:line`),
  the call site path (relative to the current directory) and line number, and the pass number (`pass 1` under `kizz run`).
* **Step key**: excluded and never stored.
  Like any source edit, adding or changing a `print()` call in the task file changes the task program's hash.
* **Tracks**: nothing.
* **Side effects**: writes to kizz's stderr.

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

* **Parameters**: none.
* Works both inside a task body and while loading a Starlark module.
* Useful for explicitly allowing the local host in a [`network`](@/reference/starlark.md#network) allow-list
  (for example, `network=[gethostname()]` or `network=["TCP:" + gethostname() + ":8080"]`).
* **Tracks**: nothing.
* **Side effects**: none.

```starlark
run("curl", "https://" + gethostname() + "/health", network=[gethostname()], expect=[0])
```

## `fail()`

`fail(value, ...)` immediately fails the task.

* **Parameters**: any number of positional values, joined with spaces into the error message
  (strings verbatim, other values via `repr()`).
* **Behavior**: aborts the task immediately.
  In a build, the task line shows `FAIL`, and the failure block at the end shows the message, call site, and Starlark traceback
  (without a `command:` line):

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

* **Module load time**: fails the task that is loading the module.
* **Build behavior**: a failed task does not stop other tasks, and steps that already finished keep their cache entries.
* **Tracks**: nothing.
* **Side effects**: fails the task; other tasks continue.

See the [Starlark specification][starlark-fail] for the standard function.

## `load()`

`load("path/to/lib.star", "name", alias = "name")` imports symbols from a Starlark module
(see the [Starlark specification][starlark-load]).
Targets starting with `<scheme>://` load a remote module fetched by kizz; all other targets load a local file.

* **Evaluation**: each module is read and evaluated once per task execution, outside the task, with the same globals;
  repeated `load()` calls for the same module in that run share the evaluated module.
* **Load order**: all modules (local and remote) are loaded before the task block's first statement executes,
  so a load failure aborts the task before it runs anything.
* **Cycles**: modules may load other modules, but direct or indirect load cycles fail the task.
* **Tracks**: the identity and source of every transitively loaded module are hashed into the task program's hash
  (and therefore every step key in the task).
  Editing a module or changing its path/URL changes step keys for every task that loads it,
  re-running their commands unless a valid cache record already exists for the new key (for example, from an earlier version).
  File accesses made by a module's top-level code
  (`fs`, `env.read()`)
  are recorded against the loading task, excluding the run directory's `.kizz.json`
  ([never a dependency](@/reference/kizz-json.md#never-a-dependency)).
* **Side effects**: any side effects of the module's top-level code (such as `fs.write()` or `print()`).
* **Errors**: unreadable or unreachable module, syntax error, load cycle, missing exported symbol,
  or a runtime error in top-level code (such as calling `run()`).

```starlark
load("../build/common.star", "go_build")

env.inherit("PATH", "HOME")
go_build("./cmd/server", output="dist/server", version="1.0.0")
```

### Local modules

Any target that does not start with `<scheme>://` is a local file path.
`#` is treated as part of the filename (for example, `lib#1.star`).

* **Resolution**: relative paths resolve against the directory of the file containing the `load()`
  (the task directory for a task block, or the module's directory for a local module).
  Absolute paths are used as-is.
* **Identity**: the module's absolute path.
* **Tracks**: the module file as a task `read`, or `probe` if missing.

### Remote modules

A target starting with `<scheme>://` (where `<scheme>` begins with a lowercase letter followed by lowercase letters, digits, `+`,
`.`, or `-`) is fetched by kizz as a remote module:

```starlark
load("github://owner/build-lib//rust/common.star?ref=v3#ttl=${LIB_TTL:-0}&on_failure=${LIB_ON_FAILURE:-fail}", "cargo_ignores")
load("https://example.com/kizz/lint.star", "lint")
load("git+https://git.example.com/team/build.git//lib/go.star?ref=main", "go_build")
```

* **Single file only**: a remote module must be a single file.
  A `git+` or `s3` URL whose path ends in `/` names a directory tree and fails the task with a message explaining
  that a module must be a single file.
  `https` and `http` URLs always name a single file, even with a trailing `/`.
* **Canonical URL**: a remote module's identity is its *canonical URL*—the URL without its `#fragment`,
  with scheme and host lowercased, and `git://` normalized to `git+https://`.
  Credentials are stripped: `git+ssh` preserves its username
  (which is part of the address) without any password, while all other schemes strip both username and password.
  The canonical URL keys the module in the cache and enters the task program's hash alongside the module's source;
  the fragment is excluded from both.
* **Credentials**: supplied in the written URL or via caller environment variables
  (see the [environment reference](@/reference/environment.md)).
  Credentials are never persisted, printed, or hashed.
* **Errors and tracebacks**: identify remote modules by canonical URL and loaded revision—for example,
  `github://owner/build-lib//rust/common.star?ref=v3 (revision 4f2c...)`—never including the fragment or password.
* **Tracks**: remote modules are not project files, so they are not recorded as file accesses against the task.
  Their contents live in the cache's fetch store.

When kizz checks upstream:

* **Once per build**: the first load of a module in a build checks upstream, and every subsequent load in that build
  (across all tasks and passes) reuses that result.
  A build sees one consistent snapshot of each module,
  and every file loaded from the same repository and `ref` comes from the same commit.
* **TTL**: with [`ttl`](@/reference/starlark.md#ttl), a module whose last successful check is still fresh is not re-checked.
* **Immutable refs**: a `github` or `git+` URL whose `ref` is a full commit SHA is immutable and never checked again once cached.
  Branches and tags are checked normally.
* **Per-scheme checks**:
    * `https` and `http`: sends `If-None-Match` and `If-Modified-Since` using stored `ETag` and `Last-Modified` headers.
      A `304 Not Modified` or matching headers counts as unchanged without re-downloading; anything else re-downloads the file.
      If the server sends neither header, kizz downloads the file on every check to compare content
      (identical content counts as unchanged).
    * `github`: queries the GitHub API for the `ref`'s commit using the stored `ETag`.
      The same commit counts as unchanged without downloading;
      a new commit re-downloads the file even if the file itself did not change.
    * `git+`: queries the remote for the `ref`'s commit; the same commit counts as unchanged.
      For a new commit, `git` fetches commits and trees without blobs and compares the file's blob ID,
      downloading the file only if the blob ID changed.
    * `s3`: requests the object with `If-None-Match` and the stored `ETag`.
      `304 Not Modified` or a matching `ETag` counts as unchanged without re-downloading; anything else re-downloads it.
* **No-op downloads**: if downloaded content matches the cached copy, kizz does not print a notice and the task program's hash
  (and cached steps) remain unchanged.
* **Offline mode**: under [`--offline`](@/reference/command-line.md#offline), upstream is never checked and `ttl` is ignored.
  Cached modules load from the fetch store;
  an uncached module fails the task with a message naming its URL and noting that the build is offline.

If a remote module's content changed since the previous build, kizz warns once per build regardless of how many tasks load it.
In `kizz build`, the warning is summarized on one line among the [warnings](@/reference/command-line.md#warnings) naming the first
affected task:

```text
warning: 1 remote module that changed; first: kizz.md:3; details: kizz why kizz.md:3
```

With `--verbose` (or immediately under `kizz run`), the full warning is printed:

```text
warning: the remote module `https://example.com/kizz/lint.star` changed since the previous build, from revision "v1" to revision "v2"
```

Every task loading the changed module re-runs its commands with status `program changed`,
and `kizz build --explain` / `kizz why` identifies the module:

```text
Lint  kizz.md:3  program changed  OK  2.1s
  step 1  go vet ./...  OK  2.1s
    ran because:
      the task program changed:
        module `https://example.com/kizz/lint.star`: from revision "v1" to "v2"
```

Relative `load()` calls inside a remote module resolve against that module's location:

* **For `github` and `git+`**: resolves within the same repository at the same `ref` and resolved commit
  (even if the branch moves in the meantime); paths escaping the repository root fail the task.
  Reading a relative file at that commit does not re-check the `ref`.
  If the parent module is fresh under its `ttl` at an older commit, relative loads read from that older commit; meanwhile,
  loading any file from that repository and `ref` directly by its own URL with an expired `ttl` checks the `ref` upstream as usual.
* **Commit-pinned caching**: every file read at a commit is cached under that immutable full commit SHA,
  so future reads at that commit (in the same or later builds) never hit the network.
  If two modules from the same repo and `ref` are fresh under their `ttl`s at different commits,
  each reads relative files at its own commit; once both commits are cached,
  subsequent builds within `ttl` make no network requests and emit no notices.
* **Updating the URL's stored copy**: reading a relative file at the loading module's commit updates the file's own URL entry in the
  fetch store only if that entry is missing or older than the loading module's check time (inheriting that check time and emitting a
  change notice if content changed).
  If the file's own URL was checked at least as recently as the loading module,
  its stored copy and check time are left intact so its own `ttl` continues to apply and no "module changed" notice is printed.
* **For `https`, `http`, and `s3`**: resolves relative to the URL's path; escaping the path root fails the task.
* **Inherited options**: relative loads always inherit the loading module's `ttl` and `on_failure`.
  Relative paths have no fragment—`#` is part of the filename,
  so `load("b.star#ttl=0", ...)` loads the file literally named `b.star#ttl=0` with the parent module's options.
* **Allowed targets**: a remote module may load a relative path or a full URL (which may have its own fragment).
  Absolute local paths fail the task.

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

* `//` separates the repository URL from the path inside it
  (since repository URLs can have arbitrary depth and branch names can contain `/`).
* `?ref=` is required on `github` and `git+` URLs and is their only query parameter; there is no implicit default branch.
  It accepts a tag, branch, full `refs/...` name, or full commit SHA; short names try tags before branches, matching `git`.
* `s3` URLs do not accept query strings; percent-encode any literal `?` in the object key.
* Unknown schemes fail the task and list the supported schemes above.
* Files fetched via `github://` are never executable because the GitHub REST API does not expose file modes;
  use `git+https://github.com/owner/repo.git//path?ref=<ref>` to preserve the executable bit.
* `git+` schemes require `git` on the caller's `PATH`.
  Kizz invokes `git` with the caller's environment
  (so SSH keys, credential helpers, and git config work),
  with interactive prompts disabled so password or host-key prompts fail immediately instead of hanging.

### The URL fragment

The `#fragment` of a remote `load()` URL specifies `name=value` options separated by `&`:
[`ttl`](@/reference/starlark.md#ttl) and [`on_failure`](@/reference/starlark.md#on-failure).
Fragments are never sent over the network and are excluded from the module's identity.

* **Validation**: malformed fragments fail the task at the `load()` line and explain what was expected.
  Errors include an empty fragment, an empty option, a missing `=`, an unknown option, a duplicate option,
  or an invalid option value (reporting where the value came from).
* **Environment expansion**: option values support shell-style `${VAR}` and `${VAR:-default}`
  (where `default` is used if `VAR` is unset or empty).
  Unbraced `$VAR` is literal text.
* **Scope**: `${VAR}` reads strictly from the caller environment
  (the environment kizz started with)—never from `.env` files or the task environment.
* **Unset variable fallback**: if `${VAR}` has no `:-default` and `VAR` is unset or empty,
  the option falls back to its built-in default and kizz warns once per `load()` statement per build
  (counted under fetch warnings in [warnings](@/reference/command-line.md#warnings) and shown in full with `--verbose`):

```text
warning: kizz.md:4: the fragment option `ttl` of the load of `https://example.com/kizz/lint.star` uses `${LINT_TTL}`, which is unset or empty in the caller environment, so `ttl` takes its built-in default, 0; write `${LINT_TTL:-<value>}` to give it a default
```

`${VAR}` expansion applies only inside `load()` URL fragments—never elsewhere in the URL, in functions,
or in any other Starlark string (use [`env.caller()`](@/reference/starlark.md#env-caller) there).

Fragment options control upstream refresh behavior without affecting the cache key.
Note that editing a literal fragment in `kizz.md` still changes the task block's source hash and re-runs its steps;
changing a fragment via an environment variable does not re-run anything.

### `ttl`

`ttl=<seconds>` — a non-negative integer; default `0`.

* `0` checks upstream once per build.
* A positive value reuses the cached copy without checking upstream as long
  as the last successful check is at most `ttl` seconds old.
  A timestamp in the future is treated as expired.
  An upstream check that confirms the module is unchanged resets its age.
* If different tasks in the same build load the same module with different `ttl` values,
  the stricter one triggers the check and its result applies for the rest of the build.
  Within a single task program, the first `load()` of a URL
  (in the task block or a module)
  governs the fetch; later `load()`s of the same URL in that program reuse it regardless of their fragment.
* `ttl` is configured solely per `load()`—kizz has no CLI flag or built-in environment variable for it.
  To make it configurable from outside, write `ttl=${LIB_TTL:-0}` and set `LIB_TTL` in the caller environment.

### `on_failure`

`on_failure=fail`, `warn`, or `reuse`; default `fail`.
Controls behavior when a cached copy exists and upstream cannot be reached.

* **Applies only to transient errors** when a cached copy is present: connection, DNS, TLS, or timeout errors; HTTP 5xx or 429;
  rate-limit refusals; or git transport failures.
* **Modes**:
    * `fail`: fails the task.
    * `warn`: reuses the cached copy and emits a warning such
      as ``warning: using the stored copy of `https://example.com/kizz/lint.star` because the check failed: ...``
      (counted under `fetch warnings` in `kizz build` [warnings](@/reference/command-line.md#warnings) and shown in full with
      `--verbose`; printed immediately and repeated in the summary under `kizz run`).
    * `reuse`: reuses the cached copy silently.
* **Definite errors always fail**: 404/410, non-rate-limit auth/permission errors, missing `ref`,
  or missing path in repo fail the task regardless of `on_failure`.
* **No cached copy**: every failure fails the task.
* **Remembered per build**: a failed check is remembered for the rest of the build and is not retried on subsequent passes.
  Under `fail`, later loads of the same module in that build also fail—even
  if another load's `ttl` would consider the cached copy fresh.
* **Isolation**: a task that fails to load a module fails on its own; other tasks continue.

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

`fetch(url, to, ttl = 0, on_failure = "fail", sha256 = None, headers = None, match = None, vendor = False)` fetches a single remote
file to `to`, or mirrors a remote directory tree into `to`, and returns a
[`fetch_result`](@/reference/starlark.md#the-result-fetch-result).
Kizz fetches content into the cache's fetch store and writes the destination from there.

* **Parameters**: `url` (`str`) and `to` (`str` or [`file`](#the-file-type)), positional or keyword;
  all remaining parameters are keyword-only.
* **Context**: works inside a task and at module top level during `load()` (attributing writes to the loading task).
  Because `env.caller()` fails at module load time,
  a top-level `fetch()` cannot read `ttl` or `headers` from the caller environment;
  call it from a function invoked by the task instead.
  Fetching only runs during `kizz build` or `kizz run`, using the build's fetch cache.
* **Returns**: a `fetch_result`.
* **Tracks**: `write` on the destination (even when unchanged) and `write` on each parent directory created,
  just like [`fs.write()`](@/reference/starlark.md#fs-write).
  `fetch()` is not a `run()` step: it has no step key, is not traced, and does not shift step numbering.
  Commands reading the fetched file treat it as a normal file input, re-running when it changes and staying cached otherwise.
* **Side effects**:
    * Creates missing parent directories and updates the destination only when its content differs
      (preserving timestamps on unchanged files).
    * A write that changes content marks the task as the file's last writer and triggers another build pass.
    * Targeting the run directory's `.kizz.json` fails the task immediately without writing, because kizz owns that file
      ([never a dependency](@/reference/kizz-json.md#never-a-dependency)).
    * For a single-file `fetch()`, if the destination is a symlink, kizz writes through the link to its target
      (failing if the target cannot be written), matching `fs.write()`.
* **Upstream checks**: follows the same rules as [remote modules](@/reference/starlark.md#remote-modules)—once per build,
  skipped within [`ttl`](@/reference/starlark.md#ttl-1), never re-checked for immutable sources, and compared per scheme.
  If a destination file was deleted or modified locally,
  kizz restores it from the fetch store without contacting upstream unless a check is due.
* **Offline mode**: under [`--offline`](@/reference/command-line.md#offline), upstream is never checked and `ttl` is ignored.
  If the source is in the fetch store, kizz writes from the store.
  If not, kizz falls back read-only to an existing destination without modifying the cache:
    * without `sha256`: reuses the existing file as-is with a warning that it cannot be verified, and sets `stale = True`;
    * with `sha256`: reuses the existing file silently if its hash matches, or fails the task naming both hashes if it differs;
    * if the destination is missing: fails the task.
    The next online build checks upstream and writes the destination normally.
* **Streaming copies**: content is copied from the fetch store in chunks, never loaded entirely into memory.
* **Destination conflicts**:
    * Two `fetch()` calls in the same build writing the same file from different sources fail the later call,
      naming both sources and call sites; multiple calls fetching the same source to the same file are allowed.
    * Writing a single file inside a directory mirrored by another `fetch()` in the same build—or overlapping two mirrors—fails the
      later call and names both.
    * Paths are compared with `.` and `..` collapsed without resolving symlinks (so `a/../b` and `b` are the same path).
* **No URL fragments**: passing a `#fragment` in `url` fails the task and directs you to the `ttl`
  and `on_failure` keyword arguments.
  `${VAR}` expansion from `load()` fragments does not exist in `fetch()`; use [`env.caller()`](@/reference/starlark.md#env-caller).
* **Trees vs. single files**: a `git+` or `s3` URL whose path ends with `/` mirrors a tree into `to`
  (see [Mirroring a tree](@/reference/starlark.md#mirroring-a-tree)).
  `https` and `http` URLs always fetch a single file, even with a trailing `/`.
  If a `git+` or `s3` URL's trailing `/` does not match whether upstream is a tree or a file,
  the task fails with a message telling you to add or remove the trailing `/`.
* **Errors**: invalid argument values (reporting the value and expected type), unusable URLs, invalid or non-writable destinations,
  and failed checks or downloads (subject to [`on_failure`](@/reference/starlark.md#on-failure-1)).

### `url`

The remote source, using any of the remote module [schemes](@/reference/starlark.md#schemes).

* `https` and `http` URLs (including query strings) are sent as written.
* Files fetched via `github://`, `https://`, `http://`, or `s3://` are never executable
  (the GitHub REST API does not expose file modes).
  Files fetched via `git+` preserve their executable bit.

### `to`

Destination path, relative to the task directory unless absolute.

* **Trailing `/` (directory destination)**: keeps the upstream filename—the percent-decoded last path segment of the written URL
  (repository path for `github`/`git+`, or object key for `s3`).
  Redirect targets and server-supplied filenames (such as `Content-Disposition`) are never used.
  If the URL has no usable last path segment
  (such as `https://example.com/`, `https://example.com`, or `https://example.com/download/latest/`),
  the call fails and asks for an explicit filename.
  If the computed file path inside the directory is already an existing directory, the task fails and names it.
* **No trailing `/` (file destination)**: writes directly to that path (renaming the file), which works with any `https`/`http` URL.
  Fails if `to` names an existing directory.
* **Trees**: `to` is always the mirror directory, with or without a trailing `/`.
  Paths are compared with `.` and `..` collapsed without following symlinks.

### `ttl`

Non-negative integer in seconds; default `0` (check upstream once per build).
With a positive value, a source whose last successful check is at most `ttl` seconds old is reused from the store without checking
upstream.
Behaves identically to [`load()`'s `ttl`](@/reference/starlark.md#ttl); invalid values fail the task.

### `on_failure`

`"fail"` (default), `"warn"`, or `"reuse"`: controls behavior when upstream cannot be reached and a cached copy exists,
matching [`load()`'s `on_failure`](@/reference/starlark.md#on-failure).
`"warn"` reuses the stored copy with a once-per-build warning
(counted under fetch warnings in `kizz build` [warnings](@/reference/command-line.md#warnings);
printed immediately and repeated in the summary under `kizz run`); `"reuse"` reuses it silently.
Failed checks are remembered for the rest of the build, so under `"fail"` later uses of the same source in that build also fail,
even if their `ttl` would consider the stored copy fresh.
Any other value fails the task.

### `sha256`

`None` (default), or a 64-character hexadecimal SHA-256 digest of the expected content.

* If the fetched content's hash differs, the task fails naming both hashes and leaves the destination untouched.
* A source with `sha256` is immutable: once matching content is in the fetch store, kizz never checks upstream again,
  regardless of `ttl`.
* A value that is not 64 hex digits fails the task before making any network request.

### `headers`

`None` (default), or a `dict[str, str]` of extra HTTP request headers (for example, an authorization token from `env.caller()`):

```starlark
fetch(
    "https://artifacts.example.com/team/tool.tar.gz",
    "build/tool.tar.gz",
    headers={"Authorization": "Bearer " + env.caller("ARTIFACTS_TOKEN")},
)
```

* Supported only for `https` and `http` URLs; passing `headers` with any other scheme fails the task.
* Sent only to the original URL's origin (same scheme, host, and port); stripped on cross-origin redirects.
* Header values are never persisted, printed, included in errors or results, or hashed into cache keys.
* Passing anything other than a `dict[str, str]` fails the task, reporting the invalid types without printing any values.

### `match`

`None` (default), or a list of patterns selecting which files in a tree to mirror:

```starlark
fetch(
    "git+https://git.example.com/org/arch.git//docs/?ref=main",
    "vendor/arch-docs/",
    match=["**/*.md", "**/*.svg"],
)
```

* Uses the same pattern syntax as [`ignore`](@/reference/starlark.md#ignore)
  (literal path, glob, or `re:<regex>`),
  anchored at the fetched tree's root and matched against each file's relative path (including for `re:`, e.g. `re:^img/.*\.svg$`).
  `*` and `?` stay within one path component and `**` crosses components, so `*.md` matches only root-level files.
* Non-matching files are skipped without error and their content is never downloaded.
* `None` mirrors all files; an empty list (`match=[]`) fails the task.
* Absolute patterns and `~/` patterns fail the task
  (patterns must be relative to the tree); malformed globs or regexes fail with the same pattern errors as `ignore`.
* Passing `match` on a single-file source or passing anything other than a list of strings fails the task.

### `vendor`

`False` (default) or `True`: stores the mirror's tracking manifest in `.kizz.vendor` inside the mirror directory
for trees committed to version control (see [Vendoring](@/reference/starlark.md#vendoring)).

* Valid for trees only; `vendor=True` on a single-file source fails before any network request.
* Non-bool values fail the task.

### Mirroring a tree

Tree fetches mirror the upstream directory into `to` so it contains exactly the files matching `match`.

* A missing `to` directory is created; an existing regular file at `to` fails the task.
* Kizz computes and validates the entire sync plan before writing or deleting anything on every call
  (not only when upstream changes).
  Each file is handled according to whether it appears in the mirror's record
  (either the cache's mirror record, or `.kizz.vendor` for a [vendored](@/reference/starlark.md#vendoring) mirror):

| File in the destination | Recorded by an earlier fetch | No record |
| --- | --- | --- |
| Same content as upstream | Nothing to do | Adopt it into the record |
| In upstream, content differs | Overwrite, with a warning if it was edited locally since it was fetched | Overwrite |
| Not in upstream, or filtered out | Delete | Stop and complain |
| Recorded file is missing locally | Restore | n/a |

* **Local edits**: a recorded file whose content differs from what `fetch()` last wrote triggers a warning naming the file
  when overwritten (counted under fetch warnings in `kizz build` [warnings](@/reference/command-line.md#warnings);
  printed immediately and repeated in the summary under `kizz run`).
* **Untracked files**: if mirroring would need to delete a file not written by `fetch()`,
  the task fails without modifying anything and lists every such file (other tasks continue).
  Move or delete those files and re-run.
* **Tracking and crash safety**:
    * Deletions are recorded as `write` changes just like file writes,
      updating last-writer attribution and triggering another build pass.
    * Mirroring refuses to write or delete the run directory's `.kizz.json`
      ([never a dependency](@/reference/kizz-json.md#never-a-dependency)).
    * The mirror record is updated before the first change and again after all files are written,
      and partial failures persist what was already done.
      After an interrupted or killed kizz process, the record may also include files that were about to be written;
      the next build cleans up cleanly without tripping on them or issuing false local-edit warnings.
    * After a power loss or OS crash, the last call's record may be lost;
      the next build treats those files under the "No record" column (adopting matching files and stopping on unexpected ones).
* **Atomic writes and temp files**: each file is written to a sibling temp file `.<name>.kizz-fetch.<pid>.<n>`
  and renamed into place.
  Leftover temp files from a killed kizz process
  (in a mirror or beside a single-file `fetch()` target)
  are cleaned up silently by the next call before checking for untracked files,
  while files being written by the current process are left alone.
  Other files merely resembling that naming pattern are treated as untracked.
* **Cache integrity**: cached tree and mirror paths are validated with the same safety rules as fresh upstream listings
  before any write or deletion, preventing a corrupted cache from touching files outside the mirror directory.
* **Directories**:
    * Directories created by `fetch()` are removed once empty; pre-existing directories, non-empty directories,
      and the mirror root itself are kept.
    * If upstream replaces a directory with a file,
      kizz removes the directory only if `fetch()` created it and everything inside it;
      otherwise the task fails before writing and names the directory.
* **Symlinks and special files**:
    * Unlike single-file `fetch()`, a symlink
      or non-regular file at a path the mirror writes is replaced directly rather than written through.
    * Any symlink elsewhere in the mirror directory
      (including directory symlinks) is treated as an untracked file: the mirror stops on it and never writes or deletes through it.
* **Changing `match` or `ref`**: updates the existing mirror in place—removing files that no longer match, writing new ones,
  and updating the recorded source.
* **Overlap and conflict rules**:
    * Nested mirrors (a mirror inside or containing another mirror from the same or an earlier build) fail and name both.
    * Two calls in the same build mirroring different sources to the same directory fail the later call;
      mirroring the same source repeatedly is allowed.
    * A single-file `fetch()` into a directory mirrored in the same build fails the later call and names both.
      A single file fetched into a directory mirrored by an earlier build is treated as an untracked file on the next mirror call.
* **Upstream entry rules**:
    * Symlinks and git submodules matching `match` fail the task naming each entry and its kind; exclude them via `match`.
    * `git+` executable bits are preserved, and mode-only changes are applied.
    * Entry paths containing `.` or `..` components, absolute paths, empty segments, NUL bytes, newlines,
      or backslashes fail the task before anything is written.
* **Efficient downloads**: upstream checks compare the git tree ID or S3 listing without downloading file contents.
  Only matching files not already in the fetch store are downloaded, so changing one upstream file downloads only that file.
  Locally deleted files are restored from the store without contacting upstream unless a check is due.
* **Offline mode**: under [`--offline`](@/reference/command-line.md#offline), upstream is never checked.
  A cached tree mirrors from the store using the same table.
  An uncached tree leaves an existing directory untouched with a single warning
  (without updating the record, so the next online build applies the "No record" column); a missing directory fails the task.
* **`sha256` unsupported**: `sha256` applies only to single files and fails on tree fetches.
* **Version control**: keep non-vendored mirrors out of Git and avoid placing other files inside a mirrored directory.
  Non-vendored mirror records live in the local cache, so on a fresh cache every existing file falls under "No record".

### Vendoring

`fetch(..., vendor=True)` manages a mirrored tree intended to be committed to version control.
Instead of storing its record in the local cache, kizz writes `.kizz.vendor` inside the mirror directory:
"a list of all files which should be in this vendored tree now, synced with the last vendor operation".

* **Format**: one line per mirrored file—64 lowercase hex characters (SHA-256), two spaces,
  and the file's path relative to the mirror directory—sorted by path in byte order with a trailing newline.
  You can verify the tree at any time by running `sha256sum --check .kizz.vendor` inside the mirror directory.
* **Stable diffs**: `.kizz.vendor` omits URLs, revisions, and timestamps so it changes only when vendored content changes.
  Paths never need `sha256sum` escaping because newlines and backslashes are rejected in entry paths.
* **Source of truth**: with `vendor=True`, `.kizz.vendor` replaces the cache record (which is neither read nor written).
  Before `.kizz.vendor` exists, all files fall under "No record": matching files are adopted, unexpected files stop the task,
  and `.kizz.vendor` is created.
* **Tracking and cleanup**: files listed in `.kizz.vendor` count as recorded;
  a file is considered locally edited if its SHA-256 differs from its entry.
  Directories containing listed files are treated as created by `fetch()` and removed when their last file is deleted.
* **Write behavior**: `.kizz.vendor` is written after the tree's files and only when its content changes.
  An unchanged tree preserves all timestamps
  (including `.kizz.vendor`),
  a moved `ref` with no selected file changes leaves `.kizz.vendor` untouched, and content updates modify only the affected lines.
* **Reserved filename**: `.kizz.vendor` at the mirror root is never mirrored, deleted, matched by `match`, or included in `files`.
  An upstream file named `.kizz.vendor` at the tree root fails the task; deeper `.kizz.vendor` files are treated as ordinary files.
* **Validation**: a malformed `.kizz.vendor` fails the task naming the offending line—invalid hash
  (must be 64 lowercase hex digits; uppercase is rejected even though `sha256sum --check` accepts it),
  wrong separator (must be two spaces), invalid entry path, duplicate path, out-of-order lines, or missing trailing newline.
* **Mode mismatch**: a non-vendored mirror (`vendor=False`) encountering `.kizz.vendor` at its root stops on it as an untracked file
  and suggests setting `vendor=True`.
* **Offline verification**: under [`--offline`](@/reference/command-line.md#offline),
  a vendored mirror with `.kizz.vendor` is verified against that manifest
  (whether or not the tree is in the fetch store)
  without writing anything: missing, unlisted, or hash-mismatched files each emit a warning naming the file,
  while a matching tree emits none.
  Without `.kizz.vendor`, standard offline mirror rules apply.
* **Recommended workflow**: put vendoring `fetch()` calls in a named task with no build tags,
  run it manually with `kizz run <name>`, and commit the result so `kizz build` in CI never rewrites committed files
  (see the [vendoring guide](@/guide/fetching.md#vendoring)).

### The result, `fetch_result`

`fetch()` returns a `fetch_result` value, which formats as:
`fetch_result(path="/work/build/schemas/api.json", files=["api.json"], changed=True, revision="\"v2\"", checked=True, stale=False)`.
Accessing any other attribute raises a Starlark error.

#### `path`

Absolute path to the destination file or mirror directory (`str`).

#### `files`

Sorted list of relative file names (`list[str]`): `[filename]` for a single file,
or every file currently in the mirror relative to the mirror directory (never including `.kizz.vendor`).

#### `changed`

`True` if this call created or modified the destination
(e.g. initial fetch or restoring a deleted file), or for a tree, created, modified, or removed any file; `False` otherwise.

#### `revision`

Content revision (`str` or `None`): the commit SHA for `github` and `git+` sources, the `ETag` for `https`, `http`, and `s3`,
or `None` if the server did not provide one.

#### `checked`

`True` if upstream was contacted in this build
(by this call or an earlier use of the same source); `False` if skipped via `ttl` or because the source is immutable.

#### `stale`

`True` if the content was not verified against upstream:

* a cached copy reused after a failed check under `"warn"` or `"reuse"`;
* under [`--offline`](@/reference/command-line.md#offline): a cached copy of a non-immutable source,
  an existing destination reused without a cached copy and without `sha256`, or a vendored tree that does not match `.kizz.vendor`.

`False` for a vendored tree verified against `.kizz.vendor` offline, an immutable source in the store,
or an offline destination matching its `sha256`.

[starlark-spec]: https://github.com/bazelbuild/starlark/blob/master/spec.md "The Starlark language specification"
[starlark-dialect]: https://docs.rs/starlark/0.14.2/starlark/syntax/struct.Dialect.html "Dialect, in the starlark crate"
[starlark-print]: https://github.com/bazelbuild/starlark/blob/master/spec.md#print "print, in the Starlark language specification"
[starlark-fail]: https://github.com/bazelbuild/starlark/blob/master/spec.md#fail "fail, in the Starlark language specification"
[starlark-load]: https://github.com/bazelbuild/starlark/blob/master/spec.md#load-statements "load, in the Starlark specification"
