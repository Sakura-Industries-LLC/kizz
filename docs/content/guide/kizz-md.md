+++
title = "The kizz.md file"
weight = 3
+++

A `kizz.md` file is ordinary Markdown whose named `starlark` code blocks define build tasks and runnable commands.
Every task automatically inherits its Markdown prose as terminal help
(`kizz run <name> --help`), and `## Tag: <name>` sections document your build tags (`kizz build <tag> --help`).

For the full grammar and error rules, see the [`kizz.md` reference](@/reference/kizz-md.md)
and the [Starlark API reference](@/reference/starlark.md).

## Discovery

Kizz starts in the current directory and scans every directory below it for files named `kizz.md` (hidden directories included).
Other Markdown files are ignored, and Git ignore rules are not consulted.

* Running `kizz build ci` at the repo root builds every `ci` task in the tree.
* Running `kizz build ci` inside `crates/api` builds only `crates/api` and its subdirectories,
  while still sharing the same local cache.

## Task block syntax

```text
```starlark <name> [tags=[a,b]] [runnable] [interactive] [cache=never] [doc="Heading Text"]
```

````markdown
## Lint

Runs Clippy across the workspace with warnings denied.

```starlark lint tags=[ci,check] runnable
env.inherit("PATH", "HOME")
run("cargo", "clippy", "--", "-D", "warnings", expect=[0])
```
````

| Attribute | Meaning |
| --- | --- |
| `<name>` | Required task name (letters, digits, `-`, `_`; case-insensitive; unique per `kizz.md`). |
| `tags=[a,b]` | Comma-separated build tags for `kizz build`. Without `tags=`, builds never select the task. |
| `runnable` | Allows running the task directly via `kizz run <name>` (default: `false`). |
| `interactive` | Grants commands marked `interactive=True` access to the terminal. Implies `runnable` and forbids `tags=`. |
| `cache=never` | Re-runs every command in the task on every build or run (same as `always=True` on every `run()`). |
| `doc="Heading"` | Explicitly binds the task to a Markdown heading above the block. |

A bare ```` ```starlark ```` block with no name is plain Markdown documentation and produces no warning.
A named block with neither `tags=` nor `runnable`/`interactive` produces a warning because nothing can run it.

## Binding documentation to tasks and tags

### Task documentation

Kizz binds each task to a heading above its block using three steps in order:

1. If `doc="Heading Text"` is set, match that heading above the block (case-insensitive; error if missing).
2. Otherwise, replace `-` and `_` in `<name>` with spaces and match a heading above the block (case-insensitive).
   For example, `install-tools` matches `## Install tools`.
3. Otherwise, fall back to the nearest heading above the block.

The Markdown prose under that heading (with `starlark` task blocks stripped) is rendered by `kizz run <name> --help`,
and its first sentence appears in `kizz list` and shell tab completion.
Multiple tasks clustered under the same heading share that section's documentation.

### Tag documentation (`## Tag: <name>`)

Document what belongs in a build tag using a `## Tag: <name>` heading:

````markdown
## Tag: ci

Everything required for continuous integration: formatting checks, Clippy, tests, and release binaries.
````

`kizz build ci --help` renders this section alongside the list of tasks carrying the `ci` tag,
and `kizz list` shows its first sentence next to `ci`.

## Writing task programs

Each task runs as a [Starlark][starlark-spec] program using the `starlark` crate's [extended dialect][starlark-dialect]
(allowing top-level `if` and `for`).
The program runs from top to bottom on every build—cached `run()` calls simply return their stored exit code and output.

### Key globals

* `run(program, *args, ...)` — execute a program directly (no shell) and return its result
  (`rc`, `signal`, `stdout`, `stderr`, `cached`).
  Lists and tuples in positional arguments expand in place, so `run("cargo", "test", task.args)` works cleanly.
  Traced commands are denied IPv4 and IPv6 network access by default.
  Grant `network` only to commands that need it, and prefer an explicit allow-list
  (such as `network=["index.crates.io", "static.crates.io"]`) over `network=True`.
  Their connections to Unix sockets are refused softly by default; [`sockets`](@/reference/starlark.md#sockets) allows them.
  See [Allow the network only where it is needed](@/guide/recommended-usage.md#allow-the-network-only-where-it-is-needed)
  for examples from kizz's own build.
* `env` — starts empty.
  Use `env.inherit("PATH", "HOME")`, `env.set(...)`, or `env.load_file(".env", required=False)`.
* `fs` — read/write text and JSON, and name files
  (`fs.read`, `fs.write`, `fs.read_json`, `fs.write_json`, `fs.exists`, `fs.executable`, `fs.list`, `fs.glob`, `fs.file`).
  Writes skip unchanged files to preserve timestamps.
* `fetch(url, to, ...)` — fetch, mirror, or vendor remote files and trees.
* `load("path/to/lib.star", "sym")` — share Starlark helpers across tasks (local or remote URL).
* `task` — metadata for the current task: `task.name`, `task.tags`, `task.selected`, `task.args`, `task.heading`, `task.dir`,
  `task.file`, `task.line`.
* `print(...)` / `print(..., debug=True)` / `fail("msg")`.

### Shared tasks with `task.selected`

When a task carries multiple tags (e.g. `tags=[fix,ci]`), inspect `task.selected` to switch behavior:

````markdown
## Format Rust

```starlark rustfmt tags=[fix,ci] runnable
env.inherit("PATH", "HOME")
mode = [] if "fix" in task.selected else ["--", "--check"]
run("cargo", "fmt", "--all", mode, expect=[0])
```
````

`kizz build ci` checks formatting; `kizz build fix ci` formats in place and then runs the rest of `ci`.

## Execution order, passes, and failure handling

* **Learned order**: Tasks initially run in directory/file order.
  Whenever task B reads a file written by task A, kizz records that edge in the cache and in `.kizz.json`,
  so future builds run A before B.
* **Settling passes**: Every pass tries all selected tasks.
  If any command ran or any task modified a file, kizz runs another pass to confirm nothing else needs to update.
  Builds stop with a clear error if oscillating tasks fail to settle.
* **Explicit exit checks**: `run()` does not fail on non-zero exits unless you pass `expect=[0]` or check `result.rc`
  and call `fail(...)`.
  Unchecked non-zero exits warn at the end of the build (or fail under `--fail-unchecked`).
* **Held failures**: During `kizz build`,
  failures are held and printed cleanly in summary blocks at the end with the last 40 lines of output
  and a `kizz why <name>` pointer.

[starlark-spec]: https://github.com/bazelbuild/starlark/blob/master/spec.md "The Starlark language specification"
[starlark-dialect]: https://docs.rs/starlark/0.14.2/starlark/syntax/struct.Dialect.html "Dialect, in the starlark crate"
