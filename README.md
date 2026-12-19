# kizz

![kizz](branding/kizz-readme-banner.png)

[![Release build](https://github.com/Sakura-Industries-LLC/kizz/actions/workflows/release.yml/badge.svg)](https://github.com/Sakura-Industries-LLC/kizz/actions/workflows/release.yml)
[![Latest release](https://img.shields.io/github/v/release/Sakura-Industries-LLC/kizz)](https://github.com/Sakura-Industries-LLC/kizz/releases/latest)
[![Documentation](https://img.shields.io/badge/docs-online-blue)](https://sakura-industries-llc.github.io/kizz/)

Kizz is a **positive-space build engine** for Linux.
Instead of starting from an empty graph and asking you to declare every input by hand,
kizz traces every command your tasks run via Linux `ptrace` and seccomp-BPF, records everything they touch as dependencies,
and lets you carve out only what should be ignored.

Build tasks live as fenced `starlark` blocks inside `kizz.md` Markdown files—so your build definitions
and your project documentation are the same file.

![A kizz build, the same build cached, kizz why and kizz execute](docs/static/demo/kizz-demo.svg)

## Quick example

Create a `kizz.md` in your project:

````markdown
# My Project

## Tag: ci

Runs all formatting, lint, and test checks.

## Count words

Counts the words in `notes.txt` and writes the total to `out/count.txt`.

```starlark count-words tags=[ci] runnable
env.inherit("PATH")
count = run("wc", "-w", "notes.txt", expect=[0])
fs.write("out/count.txt", count.stdout)
```

## Greet

Prints a greeting. Pass a name after `--`.

```starlark greet runnable
env.inherit("PATH")
who = task.args[0] if task.args else "world"
run("echo", "hello,", who, expect=[0])
```
````

Run builds, tasks, and console-rendered Markdown help directly from the terminal:

```sh
kizz list                       # List runnable tasks and build tags with doc summaries
kizz build ci                   # Run all tasks tagged `ci` (second run is cached)
kizz build fix ci               # Run tasks matching `fix` or `ci`
kizz build ci --help            # Render `## Tag: ci` docs and matching tasks
kizz run greet -- kizz          # Run one runnable task with arguments
kizz run greet --help           # Render the task's Markdown documentation
kizz why count-words            # Explain why a task ran or was cached
```

## Why positive space?

Traditional build tools (Make, Bazel, Moon, Turborepo) are **negative-space** systems:
they start with an empty dependency model and require humans—or AI agents—to manually and accurately fill in every file, config,
and transitive input.
AI agents are especially poor at managing negative space
because they have to infer hidden build relationships from imperfect information.

Kizz flips the model to **positive space**:

* Kizz sees every file read, directory listing, `stat` probe, and executable your commands touch.
* When a step re-runs unexpectedly, `kizz why <name>` tells you the exact path and access kind
  (`read`, `probe`, `list`, `exec`, `missing`).
* You carve out noise with `ignore=[...]` instead of guessing what you forgot to declare.

## Install

Download the latest Linux x86_64 binary from [GitHub Releases](https://github.com/Sakura-Industries-LLC/kizz/releases/latest),
or build from source (requires Rust 1.100+):

```sh
cargo install --path crates/kizz
```

### Enable shell tab completion

Kizz ships dynamic tab completion for build tags, runnable task names (with descriptions), and `kizz why` targets:

```sh
# Bash
kizz completions bash >> ~/.bash_completion

# Zsh
kizz completions zsh > "${fpath[1]}/_kizz"

# Fish
kizz completions fish > ~/.config/fish/completions/kizz.fish
```

### Install the agent skill

A project that uses kizz should install the agent skill, so that AI agents working in it know how to use kizz.
The installed file is a small stub that tells the agent to run `kizz skill`:

```sh
# Install the stub into the project's skills directory
kizz skill --install .agents/skills

# Print the full, current guide
kizz skill

# Or write a frozen copy that you can edit
kizz skill > path/SKILL.md
```

## Inspect any command with `kizz execute`

Before writing a task, run any program under `kizz execute` to see every file it reads, probes, writes,
or executes—no `kizz.md` or cache needed:

```sh
kizz execute --output=deps.txt -- cat LICENSE
```

```text
kizz observation report, version 1, hierarchical
trace: complete
totals: commands 1, cached 0, processes 1, programs 1, paths 16, connections 0
paths by access: read 3, probe 12, list 0, write 0, exec 2, xattr 0

command 1: cat LICENSE
  program: /usr/bin/cat
  outcome: exited with 0
  process 1, pid 7, exited with 0
    program /usr/bin/cat: cat LICENSE
      read:
        /etc/ld.so.cache: ok
        /lib/x86_64-linux-gnu/libc.so.6: ok
        /repo/LICENSE: ok
      exec:
        /lib64/ld-linux-x86-64.so.2: ok
        /usr/bin/cat: ok
```

## Remote modules and assets

Tasks can load shared Starlark modules and fetch or vendor files and directory trees over `https`, `http`, `github`, `git+`,
and `s3` URLs:

```starlark
load("git+https://git.example.com/team/build.git//lib/go.star?ref=v3", "go_build")

env.inherit("PATH")
schema = fetch("https://example.com/schemas/v2/api.json", "build/schemas/")
run("validate", "--schema", schema.path, "api.yaml", expect=[0])
```

Kizz caches fetched assets, checks upstream at most once per build, skips rewriting unchanged files,
and supports `kizz build --offline`.
See [Fetching and vendoring](https://sakura-industries-llc.github.io/kizz/guide/fetching/).

## Documentation

Read the [online documentation](https://sakura-industries-llc.github.io/kizz/), or build and preview it locally from [docs](docs):

```sh
kizz build docs
zola --root docs serve
```

The architectural specification lives in [architecture.md](architecture.md).

## Development

Tool versions are pinned in [mise.toml](mise.toml).
Install [mise](https://mise.jdx.dev/getting-started.html), then bootstrap and run the quality gate:

```sh
./bootstrap.sh
kizz build fix ci
```

See [kizz.md](kizz.md) for every check, fixer, and release task.
Machine-local overrides go in an optional, Git-ignored root `.env`
(for example, `KIZZ_TEST_SKIP_BLOCKED_SYSCALLS=1` inside restricted containers).

## Vendored SurrealKV

Kizz vendors [SurrealKV 1.4.0](vendor/surrealkv)
(licensed under [Apache-2.0](vendor/surrealkv/LICENSE))
with patches that eliminate background-thread panics when the OS refuses thread creation.
See [KIZZ-PATCHES.md](vendor/surrealkv/KIZZ-PATCHES.md).

## License

kizz is licensed under AGPL-3.0-only; see [LICENSE](LICENSE).
The Starlark standard library in [stdlib/](stdlib/) is licensed under Apache-2.0; see [stdlib/LICENSE](stdlib/LICENSE).
