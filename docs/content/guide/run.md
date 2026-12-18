+++
title = "Running one task"
weight = 7
+++

`kizz run` executes a single `runnable` task once, streaming its output live and forwarding any arguments after `--` as `task.args`.

```text
kizz run [--no-cache] [--quiet] [--explain] [--fail-unchecked] [--cache-unknown-syscalls]
         [--offline] [--output=<file>] [--compact] [--json] [NAME] [-- <arguments>...]
```

## Making a task runnable

Add the `runnable` flag (or `interactive`, which implies `runnable`) to a task's fence:

````markdown
## Greet

Prints a greeting. Pass a name after `--`.

```starlark greet runnable
env.inherit("PATH")
who = task.args[0] if task.args else "world"
run("echo", "hello,", who, expect=[0])
```
````

* Run `kizz run` with no arguments to list all runnable tasks and their doc summaries.
* Run `kizz run greet --help` to render the task's Markdown documentation in your terminal.
* Run `kizz run greet -- kizz` to execute it with `task.args == ["kizz"]`.

Task names match case-insensitively (`kizz run GREET` runs `greet`).
If multiple `kizz.md` files define a runnable task with the same name,
the one fewest directory levels below the current directory wins; a tie at the same depth is an error listing both paths.

## Live output, caching, and `--quiet`

`kizz run` uses the same cache as `kizz build`:

* A command that runs prints its command line and one-line reason, then streams stdout/stderr live.
* A cache hit prints `cached` and replays the stored output.
* `--no-cache` forces every command of the task to run (and updates the cache).
* `--quiet` suppresses live output and prints compact build-style progress instead.
* `--output=<file>` (with optional `--compact` and `--json`) writes an observation report in the same format
  as [`kizz execute`](@/guide/execute.md).

Unlike `kizz build`, `kizz run` executes only the requested task once—no other task runs and no follow-up pass occurs.

## Passing arguments

Everything after `--` is passed to Starlark as `task.args` (a list of UTF-8 strings).
Because `run()` expands lists in place, you can forward arguments directly:

```starlark
run("cargo", "test", task.args, expect=[0])
```

`kizz run test -- --release parser` runs `cargo test --release parser`, while `kizz run test` runs `cargo test`.

## Interactive tasks

Commands that read from a terminal (shells, REPLs, prompts) need two markers:

1. `interactive` on the task fence (implies `runnable`, forbids `tags=`).
2. `interactive = True` on the specific `run()` call that takes the terminal.

````markdown
## Talk

Asks for your name interactively.

```starlark talk interactive
env.inherit("PATH")
run("sh", "-c", 'printf "name? "; read n; echo "hello, $n"', interactive=True, expect=[0],
    inline_shell_reason="an example prompt, which no installed program provides")
```
````

Key rules for interactive tasks:

* Every command in an interactive task runs untraced and uncached.
* Kizz checks that stdin is a TTY before running the task; otherwise it fails immediately with status 1.
* `--quiet` and `--output` are rejected for interactive tasks (status 2).
* While an `interactive = True` command runs, Ctrl-C and `SIGQUIT` go directly to the command;
  `SIGTERM` and `SIGHUP` are forwarded once and exit kizz with status 130.

## Exit statuses

| Code | Meaning |
| --- | --- |
| `0` | Task succeeded. |
| `1` | Task failed (including failed TTY check for an interactive task). |
| `2` | Usage error, config error, unknown/non-runnable/ambiguous task name, or failed report write. |
| `130` | Interrupted by signal. |
