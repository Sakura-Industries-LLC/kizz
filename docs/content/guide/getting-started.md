+++
title = "Getting started"
weight = 2
+++

Go from installing kizz to running your first cached build, interactive help, and tab completion in a few minutes.

## Requirements

* **Linux 5.4 or later on x86_64** (`pidfd_open` and `waitid` with `P_PIDFD` are required by the tracer).
  Network allow-lists and `sockets` patterns need Linux 5.6 or later
  (`pidfd_getfd` and `openat2`); on an older kernel their checks fail closed, denying or refusing the calls that they inspect.
  A command's own Unix sockets ([`sockets`](../reference/starlark.md#sockets)) also need Linux 5.6 (`pidfd_getfd`);
  on an older kernel they are refused softly, like any other socket that `sockets` does not allow.
* **Permission to trace**: `ptrace` and seccomp-BPF must be allowed (some locked-down containers restrict them).
* Commands run under `no_new_privs`, so setuid binaries such as `sudo` will not elevate privileges.

## Installation

### Prebuilt binary

Download the latest release archive from [GitHub Releases](https://github.com/Sakura-Industries-LLC/kizz/releases/latest),
extract `kizz`, and place it on your `PATH`.

### Build from source

Requires Rust 1.100 or later:

```sh
cargo install --path crates/kizz
```

If you are developing kizz itself, run `./bootstrap.sh` from the repository root to install `kizz` and its pinned `mise` tools.

### Enable shell tab completion

Kizz includes dynamic tab completion for build tags, runnable task names (with doc summaries), and `kizz why` targets:

```sh
# Bash
kizz completions bash >> ~/.bash_completion

# Zsh (ensure the directory is in $fpath)
kizz completions zsh > "${fpath[1]}/_kizz"

# Fish
kizz completions fish > ~/.config/fish/completions/kizz.fish

# Elvish
kizz completions elvish >> ~/.config/elvish/rc.elv
```

Restart your shell (or `source` the file) and press `Tab` after `kizz build `, `kizz run `, or `kizz why `.

## Write your first `kizz.md`

Create a directory with `notes.txt` containing `one two three`, and add `kizz.md`:

````markdown
# Hello

## Tag: ci

Checks and generates artifacts for continuous integration.

## Count words

Counts the words in `notes.txt` and writes the total to `out/count.txt`.

```starlark count-words tags=[ci] runnable
env.inherit("PATH")
count = run("wc", "-w", "notes.txt", expect=[0])
fs.write("out/count.txt", count.stdout)
```

## Greet

Prints a greeting. Pass a name after `--` to customize it.

```starlark greet runnable
env.inherit("PATH")
who = task.args[0] if task.args else "world"
run("echo", "hello,", who, expect=[0])
```
````

Notice two things:

* Every task begins with a **name** (`count-words`, `greet`),
  followed by optional `tags=[...]` for `kizz build` and `runnable` for `kizz run`.
* Each task automatically binds to the Markdown heading above it
  (`## Count words` matches `count-words`), and `## Tag: ci` documents the `ci` build tag.

## Explore tasks and console help

List runnable tasks and build tags:

```sh
kizz list
```

```text
Runnable tasks:
  count-words  Counts the words in notes.txt and writes the total to out/count.txt.
  greet        Prints a greeting.

Build tags:
  ci        (1 task)  Checks and generates artifacts for continuous integration.

2 tasks in 1 kizz.md file. Use `kizz run <name> --help` or `kizz build <tag> --help` for details.
```

Read a task's or tag's full Markdown documentation in your terminal:

```sh
kizz run count-words --help
kizz build ci --help
```

## Run your first build

```sh
kizz build ci
```

```text
count-words  kizz.md:11  new  OK  0.1s
  step 1  wc -w notes.txt  OK  0.1s
build succeeded: 1 task, 0 failed, 1 ran, 0 cached  0.2s
```

Run it again—nothing `wc` touched has changed, so kizz replays the cached result:

```sh
kizz build ci
```

```text
ok: 1 task unchanged  0.0s
build succeeded: 1 task, 0 failed, 0 ran, 1 cached  0.0s
```

Edit `notes.txt` to `one two three four` and build again:

```text
count-words  kizz.md:11  changed (1 read)  OK  0.1s
  step 1  wc -w notes.txt  OK  0.1s
build succeeded: 1 task, 0 failed, 1 ran, 0 cached  0.2s
```

Pass multiple tags separated by spaces to build their union (a task with both tags runs once):

```sh
kizz build fix ci
```

## Ask why a task ran

```sh
kizz why count-words
```

```text
The most recent build ran 1 task under `kizz.md:11`.

kizz.md:11 (Count words) [ci]
  step 1: `wc -w notes.txt`
    exit: 0
    cached; 1 hit, last restored at 1765707240.002000000; ran 2 times, last at 1765707300.004000000 taking 0.1s, 0.2s in total, 0.1s on average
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

The line after `exit:` is the history of the step's record: how often it ran and was restored from the cache, and when.

If tasks with the same name exist in subdirectories, disambiguate with `<subdir>/<name>` (for example, `kizz why crates/api/test`).

## Run a single task with `kizz run`

```sh
kizz run greet -- kizz
```

```text
run `echo hello, kizz` (step 1): never run: there is no record for this step
hello, kizz
run succeeded: kizz.md:21 (Greet); 1 command ran, 0 cached
```

Pass `--quiet` after `run` for compact build-style output without live streaming.
Run `kizz run` with no arguments to list all runnable tasks.

## Trace any command with `kizz execute`

```sh
kizz execute --output=report.txt -- sh -c 'cat notes.txt | wc -w'
```

The command's output goes to your terminal as usual, and `report.txt` records every file, directory,
and program touched across the whole process tree.

## Where the cache lives

Kizz uses one local cache per machine and user, resolved in this order:

1. `KIZZ_CACHE_DIR` (must be an absolute path)
2. `$XDG_CACHE_HOME/kizz`
3. `~/.cache/kizz`

Builds and runs that share the cache do not wait for each other:
each works on a clone of the cache and merges its results back when it ends
([the clone and the merge](@/reference/command-line.md#the-clone-and-the-merge)).

Use `kizz cache clean` to prune entries for deleted files, or `kizz cache reset` to wipe cached entries for the current directory
(or `--all` for the whole cache); both wait for running builds.
`kizz cache optimize` compacts the cache, which builds also do from time to time.
