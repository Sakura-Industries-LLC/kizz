+++
title = "What kizz is"
weight = 1
+++

Kizz is a Linux build engine that treats build definitions as executable Markdown (`kizz.md`)
and discovers dependencies automatically by tracing every command it runs.

## Positive space vs. negative space

Most build tools—Make, Bazel, Moon, Turborepo—are **negative-space build tools**.
They start from an empty dependency graph and require you to manually and accurately populate every input, output,
environment variable, and transitive relationship.
Even when plugins or code generators help, the underlying model is still filling in negative space:
anything you forget to declare becomes a silent stale-cache bug.

AI coding agents are especially poor at managing negative space.
To keep a negative-space build accurate, an agent has to infer hidden file reads, compiler probes, config lookups,
and transitive dependencies from imperfect information.

**Kizz is a positive-space build tool.**
It starts by observing *everything* a command and its entire process tree touch at the Linux kernel boundary:

* every file read or executed,
* every directory listed,
* every `stat` / existence probe (including paths that did not exist),
* every file written, and
* every network or Unix socket connection; a command's IPv4 and IPv6 calls are even denied,
  except those that its `run()` allows with a `network` list of rules, or all of them with `network = True`.

Instead of guessing what to include, you only **carve out exclusions** with `ignore=[...]` when a tool touches disposable state
(like a compiler's own incremental cache).
When a task re-runs, `kizz why <name>` shows the exact paths and access kinds that changed—giving both humans
and AI agents complete, verifiable ground truth.

```text
Negative space (Make, Bazel, Moon):
  Empty graph  ──▶  Human/agent guesses & declares every input  ──▶  Missed input = stale cache

Positive space (kizz):
  Full syscall trace  ──▶  Every touched path recorded  ──▶  Human/agent carves out noise with ignore=[]
```

## How kizz works

1. **Discover**: Starting in the current directory,
   kizz finds every `kizz.md` file at or below it and parses its named `starlark` blocks and `## Tag:` documentation sections.
2. **Evaluate**: Each task is a small [Starlark][starlark-spec] program that constructs its environment
   (starting from empty), calls `run(...)`, reads or writes files with `fs`, and decides what counts as failure.
3. **Check & trace**: Before executing a `run()` command, kizz checks its recorded dependencies against the file system in parallel.
   If nothing changed, it replays the cached exit status and output.
   Otherwise, it runs the command under `ptrace` + seccomp-BPF and records every path the process tree touched.
4. **Settle**: If any command ran or a task program modified a file,
   kizz learns producer-consumer edges and checks tasks again in a confirming pass until nothing changes.

## Commands at a glance

| Command | Purpose |
| --- | --- |
| `kizz build <tag...>` | Run all tasks matching any of the given tags (e.g. `kizz build fix ci`). |
| `kizz run <name> [-- args...]` | Run one `runnable` task with live output and optional arguments. |
| `kizz list [tag...]` | List runnable tasks and build tags with their Markdown doc summaries. |
| `kizz why [target]` | Explain why commands ran or were cached in the most recent build. |
| `kizz execute --output=FILE -- <cmd>` | Trace any command outside `kizz.md` and report every path it touched. |
| `kizz cache clean \| reset \| optimize` | Prune stale entries, wipe cached records, or compact the cache. |
| `kizz completions <shell>` | Emit dynamic tab-completion setup for Bash, Zsh, Fish, or Elvish. |

Pass `--help` after a task name (`kizz run <name> --help`) or build tag
(`kizz build <tag> --help`) to render its Markdown documentation directly in your terminal.

## Core design principles

* **No hand-written dependency lists.**
  Kizz observes dependencies from real execution; missing paths that a tool probed are dependencies too.
* **Tool-agnostic.**
  Kizz has no built-in knowledge of Cargo, Go, npm, or any other tool.
  Tool caches are tracked like normal files until you exclude them with `ignore=[...]`.
* **Explicit environments.**
  Every task starts with an empty environment and opts into only the variables it needs (`env.inherit("PATH")`).
* **Explainable by default.**
  Every re-run has a concrete reason, access kind, and last-writer attribution in `kizz why` and `--explain`.
* **Explicit error handling.**
  A non-zero exit code never fails a task silently—either pass `expect=[0]` or inspect `result.rc`.
  Unchecked non-zero exits produce warnings (or fail under `--fail-unchecked`).
* **Git-independent.**
  Discovery depends only on the directory tree, never on Git.

## What kizz is not

* **Not a sandbox or hermetic runner.** Tasks see the real file system.
  Use a container when you need isolation.
* **Not a package manager.**
  `fetch()` and remote `load()` retrieve exact URLs you specify, without version solving.
* **Not a remote cache.**
  The cache is local to one machine and user.
* **Not a daemon host.**
  Background build daemons (Gradle, `sccache`, etc.) do work outside the traced process tree,
  so kizz cannot observe their file accesses.
* **Linux x86_64 only** today (Linux 5.4+ with `ptrace` and seccomp-BPF).
  An aarch64 tracer is listed in [Planned features](@/guide/planned.md).

## Prior art

* [Riker](https://www.usenix.org/conference/atc22/presentation/curtsinger) — tracing build scripts with `ptrace` and seccomp-BPF;
  the reference for kizz's tracer.
* [Rattle](https://arxiv.org/abs/2007.12737) — speculative execution and learned ordering passes.
* [BuildXL's two-phase cache lookup][buildxl] — step-key lookup followed by observed input validation.

[buildxl]: https://github.com/microsoft/BuildXL/blob/master/Documentation/Wiki/Advanced-Features/Two-Phase-Cache-Lookup.md
[starlark-spec]: https://github.com/bazelbuild/starlark/blob/master/spec.md "The Starlark language specification"
