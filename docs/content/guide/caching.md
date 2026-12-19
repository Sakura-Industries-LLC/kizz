+++
title = "Caching"
weight = 4
+++

This page explains how kizz decides when to skip a command and which options control what it tracks.

## Overview

Kizz records everything a command touches and skips it on later builds if none of its recorded inputs have changed.
A command runs when:

* kizz has no cached record for it, or a recorded input has changed;
* its `run()` call sets `always = True`, its task is marked `cache=never`, or you pass `kizz run --no-cache`;
* its previous result could not be cached (for example, it was killed by a signal);
* it is marked [`untraced = True`](@/reference/starlark.md#untraced)
  (runs once per build without dependency tracing, and its result is never reused across builds); or
* its task is marked [`interactive`](@/reference/kizz-md.md#interactive)
  (every command in an interactive task is untraced, never cached, and runs every time `kizz run` reaches it).

Whenever kizz runs a command, it reports why.

## What kizz records

A *step* is a single `run()` call in a task.
For each step, kizz records every path touched by the command and its process tree, along with how each path was used.
Paths matching the step's `ignore` patterns are excluded, as is the run directory's `.kizz.json`
(which is [never a dependency](@/reference/kizz-json.md#never-a-dependency)).

Kizz tracks six access kinds:

* `read`: file content was read.
* `probe`: existence or metadata was checked, including lookups for paths that did not exist.
* `list`: a directory's entries were read.
* `write`: the path was created, modified, renamed, removed, or had its metadata changed.
* `exec`: the path was executed as a program, or loaded by the kernel as a `#!` interpreter or ELF loader.
* `xattr`: the path's extended attributes were read or listed.

Missing paths are dependencies too: if a command probed a path that did not exist and that path later appears, the step runs again.
Directory listings are also dependencies, including the order in which the file system returns the entries.

When a command finishes, kizz snapshots the state of every path it touched:

* **Regular files that were read or executed**: size, timestamps, inode, device, type, permissions, owner,
  and a BLAKE3 hash of the content.
* **Other regular files** (only probed or written): the same metadata, without a content hash.
* **Directories**: type, permissions, owner, and timestamps; for listed directories, a hash of the entries in order.
* **Symbolic links**: the link target and the state of the target path.
* **Devices, FIFOs, and sockets**: type only.
* **Paths under `/proc` or `/sys`**: recorded as accessed, but not compared on cache checks unless explicitly tracked with `track`.

If a command read or listed extended attributes on a path, kizz also records their names and a hash of each value.
Finally, the step record stores the command's exit status, captured output, and the machine state when the command started.

## Step keys

Each step record is indexed by a *step key*—a hash of everything known before the command starts:

* the task program's hash (covering the task block and every module it loads);
* the absolute working directory, arguments, environment, and `stdin` text or bytes
  (for a `stdin` file, the key includes its path, and the cache check compares the file's content);
* the capture mode, `ignore` and `track` patterns, `timestamps` flag, and `machine` names;
* the occurrence number, distinguishing identical commands run earlier in the same task.

Changing any of these produces a new key with no existing record, so the step runs.

Options that control *how* kizz runs or checks a step—`always`, `stream`, `expect`, `network`, `sockets`,
and `inline_shell_reason`—are excluded from the step key, as are task options.
Because `network` is not part of the key, changing allow-lists, resolved DNS addresses, or DNS servers
([`--dns-server`](@/reference/command-line.md#dns-server) and `KIZZ_DNS_SERVERS`)
never invalidates a cached step, and cache hits do not perform DNS lookups.
Kizz resolves hostnames only on a cache miss, right before starting the command, using an in-memory per-invocation name cache
(see [Names in rules](@/reference/starlark.md#names-in-rules)).
Hostnames queried through kizz's [DNS interception](@/reference/starlark.md#dns-lookups) are saved with the step
(up to 1024 distinct names per command, plus an overflow count)
so [`kizz why`](@/reference/command-line.md#kizz-why) can display them, but DNS queries, answers,
and servers are never part of the step key or cache check.

Step keys use each task's absolute directory rather than the directory where you invoked kizz.
Building in a subdirectory and then running a build higher in the tree reuses the cached results from below.
Moving a project to a different path invalidates the cache; relocatable caches are [planned](@/guide/planned.md).

## The cache check

<!-- rumdl-disable-next-line MD057 -->
![Flowchart showing step key lookup, parallel input validation, cache hit replay, pure-output restoration, and ptrace tracing on cache miss](../../diagrams/build-cache-lifecycle.png)

When kizz finds a record for a step, it checks every recorded path against the file system in parallel:

* **Cache hit**: Everything matches.
  `run()` returns the recorded exit status and output without running the command.
* **Output restoration**: Every difference is on a *pure output*—a regular file, directory,
  or symbolic link that the command wrote without reading, executing, listing, or reading extended attributes on it.
  Kizz restores the missing or modified outputs from `<cache>/outputs/` instead of re-running the command,
  and reports `restored (N)`.
  Read-write files (such as source files edited in place by a formatter) are never overwritten from the cache;
  changing one re-runs the command.
* **Cache miss**: Any input, read-write path, or tracked machine state differs.
  Kizz re-runs the command and lists every difference in its explanation.

Kizz compares a regular file that was read as follows:

* A change in type, permissions, or owner is always a change, regardless of content.
* A different file size is a change, detected without hashing.
* Matching size and metadata count as unchanged.
* Matching size with different timestamps, inode, or device triggers a content hash.
  If the hash matches, the file is unchanged, and kizz updates the stored metadata so the next check is fast.
* A file modified within two seconds of when its record was written is always hashed,
  because coarse filesystem timestamps cannot prove it is unchanged.

Files that were not read have no stored hash, so any change in size or metadata counts as a change.
Listed directories are re-listed and compared entry by entry, in order.
Tools that preserve modification times (`tar`, `rsync -t`, `cp -p`) still update the file's change time (`ctime`),
so kizz still detects rewritten files.

## What makes a command run again

A command re-runs for any of these reasons, and kizz reports which one triggered it:

* **Never run**: no record exists for this step.
* **Task program changed**: the task block or a loaded module changed.
* **Arguments changed**: reported word by word.
* **Environment changed**: lists added, removed, and modified variables (values are shown only with `--verbose`).
* **Step configuration changed**: working directory, `stdin`, capture mode, `ignore` patterns, `track` patterns, `timestamps`,
  or `machine` changed.
* **Inputs changed**: lists each changed path, its [access kind](#access-kinds-of-a-changed-input), what changed,
  and who last wrote it.
* **Tracked machine state changed**: shows the old and new values for each changed field.
* **Forced execution**: the command has `always = True`, the task has `cache=never` or `interactive`,
  or you passed `kizz run --no-cache`.
* **Uncacheable previous run**: explains why the last run could not be cached.

During `kizz build`, kizz prints a short status on each executed task or step line, such as `new`, `changed (2 read, 1 probe)`,
or `always`.
This short status shows only the reason kind and counts—never file paths or variable names
(see [the command-line reference](@/reference/command-line.md#output-of-a-build) for the full list).
The counts in `changed` group inputs by their summary access kind, described below.
Use `kizz build --verbose` to see details under each status line,
or `kizz build --explain` and `kizz why` for the complete explanation with one path or name per line.

## Access kinds of a changed input

In an explanation, each changed input shows how the command accessed the path followed by what changed:

```text
ran because:
  2 inputs changed:
    read   `src/lib.rs`: content changed (hash differs); last written by something outside kizz
    probe  `/run/.containerenv`: metadata only, not read, so not hashed: inode 1234 → 5678, modified 1764756131.000000000 → 1764756463.000000000; last written by something outside kizz
```

The access kinds match what kizz [recorded](#what-kizz-records), plus two additional labels:

* `read`: the command read the file's content; kizz compares it by hash.
* `exec`: the command executed the path as a program.
* `list`: the command listed a directory; the explanation names entries that appeared, disappeared, or changed type.
* `xattr`: the command read or listed extended attributes; the explanation names the changed attributes.
* `probe`: the command checked existence or metadata without reading the file.
  Because kizz did not hash it, the explanation lists each changed field with old and new values: `size`, `modified`, `changed`,
  `inode`, `device`, `mode`, and `owner` (timestamps are seconds since the Unix epoch).
* `missing`: the command looked for the path and did not find it, and the path has since appeared.
* `write`: shown for paths the command wrote (either written alongside another access, or write-only).
* `unknown`: the stored record does not include an access kind for the path.

When a command accesses a path in multiple ways, kizz lists all kinds in priority order, such as `read+probe` or `read+write`.
The first kind is the summary kind used in status counts.
The priority order is: `read`, `exec`, `list`, `xattr`, `probe`, `missing`, `write`, `unknown`.

A `probe` or `missing` access means the command never read the file's content.
Even so, a changed inode or timestamp on a probed path (such as a container marker file recreated on boot) still re-runs the step.
These paths are often good candidates for an [`ignore` pattern](#ignore),
but only you know whether the tool actually depends on that metadata or on the path's absence.
Kizz reports the access kind and never guesses whether ignoring a path is safe;
see [the table of the access kinds](@/reference/command-line.md#access-kinds-and-excluding-a-path) for what each kind implies
and what you trade off by ignoring it.

## Results that are not cached

Some runs cannot be cached and will run again in future builds.
On the next run, the explanation states why the previous run was not cached
(unless `always`, `cache=never`, `interactive`, or `kizz run --no-cache` takes precedence, since kizz checks those first).
Within the same build, a later pass only re-runs such a command if one of the paths it touched changes.

A run is not cached if:

* the command was killed by a signal (including Ctrl-C);
* the tracer reports an incomplete trace (for example, the command called `chroot` or mounted a file system);
* the command made a system call unknown to the tracer, unless you pass `kizz build --cache-unknown-syscalls`;
* an external process modified a file after the command read or executed it
  (a race condition)—kizz
  prints a prominent warning and reports each affected file as `changed by something else while the command ran`; or
* the command failed to start for a reason other than a missing or non-executable program.

Until a touched path changes, later passes in the same build return the same result with `cached` set,
and a command that failed to start fails its task again with the same error.
If a command's program is missing or not executable, the task fails and re-runs once the program appears.
If the tracer itself fails, the task fails without writing a record, and later passes in the same build do not retry it.
The next build behaves as if the failed trace never happened:
any older record for that step remains intact and can still produce a cache hit if its inputs match.

### A command that rewrites its own input

A command that reads or executes a file and then modifies it during the same run
(such as a tool updating its own lock file) is not treated as a race and can still be cached.
Kizz checks whether the file actually changed by comparing its content hash before the first write against its content hash
after the command exits—never by timestamps or open flags alone.

* If every self-modified file ends up with the same content, nothing changed:
  the result is cached and does not trigger another pass.
* If the content changed, kizz records the new state and re-runs the step on the next pass (usually in the same build).
  If that second run leaves the file unchanged or writes the same content, the build settles.
* If an external process also modified the file between the command's read and its write,
  kizz treats it as a race and does not cache the run.

The explanation lists self-modified files with the kind `read+write` (or `exec+write` for an executable):

```text
rewrote 2 of its own inputs:
  read+write  `mise.toml`: rewritten by this command, content changed; runs again next pass
  read+write  `mise.lock`: rewritten by this command with the same content
```

The follow-up run shows status `changed (1 read)` and explains the cause:

```text
ran because:
  1 input changed:
    read+write  `mise.toml`: rewritten by this command, content changed; last written by this command on its previous run
      re-ran because `mise.toml` changed; this command writes that file and also reads it
```

A command that changes its own input on every single run will never settle;
see [the kizz.md page](@/guide/kizz-md.md#execution-order-passes-and-failure-handling) for how kizz detects
and stops non-settling builds.

## Specifying caching

You control caching through `run()` arguments, task options, and `kizz run` flags.
See the [Starlark reference](@/reference/starlark.md) for the complete parameter list.

### always

`run(..., always = True)` forces a command to run in every build that reaches it.
Use this for commands with side effects kizz cannot observe, such as uploads, downloads, or notifications.
The command runs at most once per build (on the first pass that reaches it), and later passes in the same build reuse its result.
Kizz still traces its dependencies: if it rewrites a file with identical content, downstream steps stay cached.

```text
Upload  kizz.md:5  always  OK  0.4s
  step 1  echo uploading  OK  0.4s
```

### timestamps

`run(..., timestamps = True)` treats a changed modification or change time on any read, executed, listed,
or probed file or directory as a cache miss, even if the content is identical.
Use this for tools like `tar` or `zip` that embed file timestamps in their output.
Access times (`atime`) and symbolic link timestamps are never compared.

### machine

Machine and process state can affect command output.
Kizz records this state with every step, and `run(..., machine = [...])` selects which fields invalidate the cache when they change:

* `kernel`: kernel release and version.
* `limits`: all soft and hard resource limits.
* `affinity`: CPUs the command is allowed to run on.
* `memory`: total and available memory.
* `filesystem`: type and mount flags of the working directory's file system.
* `disk`: total size and free space of that file system.

Because available memory and free disk space fluctuate constantly,
steps that include `memory` or `disk` will re-run on almost every build.
Passing an unknown name fails the task.

### track

`run(..., track = [...])` lists `/proc` and `/sys` files whose contents should count as step inputs.
Kizz hashes each tracked file when recording the step and re-reads it during cache checks.
Patterns use the same syntax as `ignore`.

### ignore

`run(..., ignore = [...])` excludes matching paths from the step's recorded dependencies.
Each pattern can be a literal path, a glob, or a regular expression prefixed with `re:`, matched against absolute paths.
Relative globs are anchored at the task directory, and a leading `~/` expands to the caller's home directory.
You can define reusable sets as Starlark variables, such as `GO_CACHE = ["~/.cache/go-build/**"]`.
`kizz why` reports how many accesses each step ignored.

Kizz applies one built-in exclusion that patterns cannot override:
the run directory's `.kizz.json` is [never a dependency](@/reference/kizz-json.md#never-a-dependency).

### cache=never

The task option `cache=never` forces every command in the task to run on every build that reaches it,
just as if each `run()` had `always = True`:

```text
run `true` (step 1): its task is marked `cache=never`
```

Nothing can turn a `cache=never` command into a cache hit.

### kizz run --no-cache

`kizz run --no-cache` runs every command in the target task even if it would otherwise be a cache hit,
and still records each new result:

```text
run `echo hello, world` (step 1): `kizz run --no-cache` was given
```

There is no flag to force caching: commands marked `always` or inside `cache=never` tasks always run.

## /proc and /sys

Files under `/proc` and `/sys` expose kernel interfaces, and many change on every read.
Kizz records accesses to them so `kizz why` can show what a command touched, but by default they never trigger a rebuild.
Use `track` to opt specific paths into cache checks.
Tracking per-process paths such as `/proc/self` is rarely useful,
because during cache checks they refer to kizz itself rather than the traced command.

## Behavior kizz cannot see

Kizz assumes that a command's output depends only on observed file accesses—not on wall-clock time, randomness, network responses,
or process IDs—and that it has no external side effects beyond the files it writes.
Mark any command that breaks these assumptions with `always = True`.

* **IPv4 and IPv6 networking**: Denied by default for traced commands, because network responses are invisible to the cache.
  The first disallowed call kills the command, stops the build, and discards the step record so nothing is cached.
  To allow specific destinations, pass an allow-list with [`network = [...]`](@/reference/starlark.md#allow-lists);
  any other destination is still denied the same way.
  Pass `network = True` to allow all traffic without filtering.
  In both cases, kizz records every connection
  (shown in `kizz why`) and caches the step as usual, so add `always = True` if the remote response can change.
  [`untraced`](@/reference/starlark.md#untraced) commands are not subject to network checks.
* **Unix sockets**: Controlled by [`sockets`](@/reference/starlark.md#sockets), not `network`.
  By default, Unix socket connections are softly refused with `ECONNREFUSED` without killing the command or failing the build,
  and are logged under `--verbose` and in observation reports.
  Pass `sockets = True` or a list of patterns to allow them.
  Sockets bound by the command's own process tree are always allowed.
  The step is cached as usual, and `kizz why` lists its connections.
* **Unknown system calls**: If a command invokes a system call the tracer does not recognize,
  kizz warns about it by number and refuses to cache the run unless you pass `--cache-unknown-syscalls`.
* **Special files**: Devices, FIFOs, and sockets are compared by type only, never by the data they transfer.

## The learned order and .kizz.json

Alongside step records, the cache stores the *learned order* of tasks—which task consumed files written by another—so future builds
run producers before consumers.
Because the local cache is not portable and is not committed to Git,
a successful `kizz build` also writes this ordering to `.kizz.json` in the directory where you ran kizz.
Committing `.kizz.json` gives fresh CI builds the task order up front, avoiding extra settling passes.
When the local cache already has learned ordering for a task, the cache takes precedence;
`.kizz.json` is only a hint and never fails a build.

Kizz's own reads and writes of `.kizz.json` are not traced, so they are never step inputs.
In addition, the run directory's `.kizz.json` is never a dependency of any step or task:

* accesses to it are omitted from step records and counted as ignored accesses;
* a command writing to it does not record a last writer or create a learned-order edge;
* a task program writing to it directly fails the task, because kizz owns the file; and
* directory listings for the run directory exclude `.kizz.json` when recorded and compared.

As a result, creating, modifying, or deleting the run directory's `.kizz.json` never triggers a rebuild.
This rule is fixed—no CLI flag, `kizz.md` setting, or [`ignore` pattern](#ignore) can disable it.
A `.kizz.json` file in any other directory (including subdirectories) is treated as an ordinary file.
See [The .kizz.json file](@/reference/kizz-json.md) for format details
and [recommended usage](@/guide/recommended-usage.md#other-good-habits) for workflow advice.

## The cache identity

A kizz cache is tied to the machine and user that created it and cannot be copied elsewhere.
When kizz creates the cache database, it stamps it with the hostname, user credentials, umask, machine architecture, and CPU model.
If any of these values differ later, kizz refuses to use the cache, reports every mismatch, and exits with status 2.
You can wipe an incompatible cache with `kizz cache reset --all`, or point to a separate cache with `KIZZ_CACHE_DIR`.

## Builds that share the cache

<!-- rumdl-disable-next-line MD057 -->
![Diagram showing concurrent builds cloning the cache database, running lock-free in parallel, and merging journals back under a brief lock](../../diagrams/cache-clone-merge.png)

Multiple `kizz build` and `kizz run` processes can share one cache concurrently without blocking each other.
Each invocation acquires the cache lock only briefly: once at startup to clone the cache database,
and once at the end to merge its changes back.
While tasks execute, each build reads and writes only its own database clone, starting from everything merged before it began.
Fetched content and stored outputs remain shared at the cache root.
If another process holds the lock, kizz prints which process it is waiting on.

Merging follows one simple rule: for every entry written by the build, the newest result wins
(whether from this build or from another build that merged earlier).
Step records win or lose as a whole, and any entry under a path wiped by `kizz cache reset` after the build started is dropped.
Even a suboptimal merge pick only causes an extra rerun—never an incorrect build—because a cached step is reused only
when every recorded input still matches the disk.

* A build's or run's results appear in `kizz why` and become visible to other runs once merged.
* A build interrupted with Ctrl-C still merges its results.
  If a build crashes or is killed forcefully, its clone stays on disk and the next build or run merges it.
* If a merge fails, kizz preserves the build's exit status
  and prints `this run's results were not merged into the cache yet:` with the reason on stderr.
  Later builds retry the merge up to three times;
  a clone belonging to a cache wiped with `kizz cache reset --all` is dropped with a notice.
* `kizz cache clean` and `kizz cache reset` wait until all active builds and runs finish.

Sharing a cache does not make concurrent builds in the *same worktree* safe: their commands will still overwrite each other's files.
See [The clone and the merge](@/reference/command-line.md#the-clone-and-the-merge) for all details.

## Fetched content

Remote modules and files retrieved by `fetch()` live in the fetch store inside the cache,
under the same [cache identity](#the-cache-identity) as other records:

* **Source records**: One record per canonical URL, storing the latest fetched content, revision,
  validation metadata for the next check, and the timestamp of the last successful check.
* **Content files**: Stored in the cache directory by content hash, deduplicating files shared across sources or builds.
* **Git repositories**: One bare, partial repository per Git remote, storing fetched commits, trees,
  and only the file blobs that builds actually used.
  Each fetched commit keeps a ref under `refs/kizz/` so Git does not garbage-collect it.
  These refs accumulate over time; `kizz cache clean` and path-scoped resets keep the repositories,
  and only `kizz cache reset --all` removes them.
* **Mirror destination records**: For non-vendored mirrors, records the files written and directories created.

Kizz checks each upstream source at most once per build: the first use queries upstream, and later uses in the same build
(in other tasks or later passes) reuse that result so the entire build sees one consistent version.
Setting a [`ttl`](@/reference/starlark.md#ttl-1) skips upstream checks while the previous check is still fresh,
and sources pinned to a full commit ID or a `sha256` hash are never checked again once stored.
Kizz writes a fetched file into the project only when its content changes,
so commands that read it stay cached until the file actually updates.
Fetched content belongs to the local cache and cannot be copied between machines.

An offline build ([`--offline`](@/reference/command-line.md#offline)) never contacts upstream servers.
It relies on content already present in the local cache.
With a new or empty cache, existing fetched files and mirrors in the project are used as-is:

* a file with `sha256=` is verified against its hash (a match succeeds without warning; a mismatch fails and prints both hashes);
* a vendored tree is still verified against its `.kizz.vendor` manifest;
* any other existing file or mirror is used unverified with a warning; and
* remote modules cannot be loaded without a cached copy.

`--offline` does not change command caching and does not allow or block command network access,
which is controlled by [`network`](@/reference/starlark.md#network).
See [Working offline](@/guide/fetching.md#working-offline) for full details.

## Cleaning up the cache

The cache only grows during normal builds.
Use the `kizz cache` subcommands to reclaim space.
They modify only cache state—never project files—except in the single [mirror cleanup](#cleaning-up-mirrors) case below.
`kizz cache clean` and `kizz cache reset` wait for all active builds and runs to finish,
discard leftover clones from crashed builds without merging them, and compact the cache when done.

* `kizz cache clean`: Removes records for files and dependencies that existed when recorded but no longer exist on disk.
  Any step record depending on a vanished file is removed as a whole.
  Dependencies on paths that were already missing when recorded are kept, since they are still valid.
  This command does not ask for confirmation because the worst-case outcome is a rebuild.
  It also removes unreferenced fetched content, temporary files in the fetch store,
  and destination records for mirrors whose directories no longer exist, while keeping source records, their referenced content,
  and cached Git repositories.
* `kizz cache reset [path]`: Wipes all entries for tasks under `path`
  (defaulting to the current directory), including their recorded fetches and mirror destination records.
  Source records, fetched content, and Git repositories are kept because builds share them by URL.
* `kizz cache reset --all`: Wipes the entire cache, including the fetch store and all cached Git repositories and `refs/kizz/` refs.
* `kizz cache optimize`: Merges any leftover clones from crashed builds and runs,
  then compacts the cache database to reclaim deleted space and speed up reads.
  It can run while builds are active and prints a summary such as `cache optimized: 4 tables → 1, 16.1 MB → 15.8 MB, 0.21s`.
  Builds compact the cache automatically from time to time, so manual optimization is rarely needed.

Both `reset` forms show what will be removed and prompt for confirmation.
Pass `--yes` to skip the prompt; without a terminal, `kizz cache reset` refuses to run unless `--yes` is provided.

```text
checked 7 recorded paths; 0 no longer exist
nothing to remove: no cache entry is about a file that no longer exists
```

### Cleaning up mirrors

Each non-vendored mirror created by `fetch()` has a destination record in the cache listing the files it wrote
and the directories it created.

* `kizz cache clean` removes destination records for mirrors whose directories no longer exist,
  along with unreferenced fetched content, without touching project files.
* `kizz cache reset [path]` removes destination records for mirrors at or under `path`,
  while keeping shared source records and fetched content.
  `kizz cache reset --all` removes everything in the cache.

If a reset would remove a mirror's record while its files still exist in the project, those files would become untracked.
Kizz lists each affected mirror along with any files modified since they were fetched, and asks how to proceed:

* `--remove-mirrors`: Deletes only the mirror's recorded files
  (including modified ones) and any directories created by the fetch that become empty.
  Files not written by a fetch remain untouched, along with their parent directories.
  Kizz never deletes paths beneath a symbolic link or non-directory.
  If a record contains an invalid mirror path
  (such as an absolute path or one containing `..`),
  the reset aborts with status 2 before deleting anything and names the offending paths.
  If deleting a file fails, the reset stops with status 2, reports what was already deleted, and does not remove any cache entries.
  This is the only case where a cache command modifies project files.
* `--keep-mirrors`: Leaves the mirrored files in place, untracked.
  The next build that fetches into that directory adopts files matching upstream, overwrites modified ones,
  and stops if it encounters a file that upstream does not have.
* **Interactive prompt**: On a terminal without either flag, kizz asks whether to leave the mirrored files untracked;
  answering "no" cancels the entire reset.
* **Non-interactive or `--yes`**: With `--yes` or without a terminal, you must pass either `--remove-mirrors` or `--keep-mirrors`.

Vendored trees and single fetched files do not have destination records, so resets never touch them.
A cache belonging to another machine, user, or schema version is wiped without a mirror option,
and `--remove-mirrors` is refused for it because its stored paths belong to another machine.
See the [command-line reference](@/reference/command-line.md#kizz-cache-reset) for the complete rules.

## Explanations

Kizz always explains why a command ran so you never have to guess why a target keeps rebuilding.

* `kizz build` prints a short status for each task and command that ran.
  `--explain` prints the full reasons—including for cached commands—with one path or name per line.
* `--verbose` also lists cached commands, shows details under each status line
  (up to 20 entries per list), and prints the values of changed environment variables.
* `kizz why [path]` shows the reasons recorded by the most recent build for tasks under `path`,
  once that build has [merged](#builds-that-share-the-cache) its results.
  It also lists untracked `/proc` and `/sys` accesses, network connections, ignored accesses,
  and unknown system calls for each step.
  Below each step's result, one line summarizes the step record's lifetime history: how many times it was served from cache
  (and when last), and how many times it ran (when last, and how long it took).
  This line reflects cumulative history rather than the current build's outcome:
  a step that ran in this build can still show `cached; 3 hits` from previous builds,
  while the next line states what happened in this build.

When a step re-runs because of a file written by itself or another step on every build, the explanation calls this out.
If a step re-runs in consecutive builds for the same self-inflicted reason,
kizz prints a prominent warning so you can decide whether to add an `ignore` pattern.
