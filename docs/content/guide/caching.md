+++
title = "Caching"
weight = 4
+++

This page explains how kizz decides that a command can be skipped, and the options that change what it tracks.

## Overview

Kizz records what each command touched, and normally skips a command whose recorded inputs have not changed.
A command runs anyway when kizz has no record for it, or when something it recorded has changed.
It also runs in every build that reaches it when its `run()` has `always = True`, when its task is marked `cache=never`,
or under `kizz run --no-cache`.
And a command whose previous result could not be cached, such as one that a signal killed, runs again.
An explicit [`untraced = True`](@/reference/starlark.md#untraced) command also runs once per build,
but its dependencies are not observed and its result is never reused across builds.
Every command of a task marked [`interactive`](@/reference/kizz-md.md#interactive) is untraced and never cached:
it runs every time `kizz run` reaches it.
Every time a command runs, kizz says why.

## What kizz records

A *step* is one command that a task runs with `run()`.
For each step, kizz records every path that the command and its whole process tree touched,
apart from those that the step's `ignore` patterns match and the run directory's `.kizz.json`,
which is [never a dependency](@/reference/kizz-json.md#never-a-dependency), with how it touched it:

* read: content was read
* probe: existence or metadata was checked, including lookups that found nothing
* list: a directory's entries were read
* write: the path was created, modified, renamed, removed or had its metadata changed
* exec: the path was run as a program, or the kernel loaded it to run one, as a `#!` interpreter or an ELF loader
* xattr: the path's extended attributes were read or listed

A lookup that finds nothing is a dependency: when the path appears, the step runs again.
A directory listing is a dependency too, including the order in which the file system returns the entries.

When the command finishes, kizz records the state of every path it touched:

* a regular file that was read or run: its size, times, inode, device, type, permissions, owner and a BLAKE3 hash of its content;
* any other regular file, such as one that was only checked or written: the same metadata, without a hash;
* a directory: its type, permissions, owner and times, and for a listed one, a hash of its entries in their order;
* a symbolic link: its target, and the state of what it points to;
* a device, FIFO or socket: its type only;
* a path under `/proc` or `/sys`: that it was used, which is never compared unless the step tracks it.

A path whose extended attributes were read or listed also records their names and a hash of each value.

The record also holds the command's exit status, its captured output, and the state of the machine when it started.

## Step keys

Each step's record is stored under a *step key*, a hash of everything that is known before the command runs:

* the task program's hash, covering the block and every module it loads;
* the absolute working directory, the arguments, the environment and the `stdin` text or bytes, or for a `stdin` file its path,
  whose content the cache check compares instead;
* the capture mode, the `ignore` and `track` patterns, whether `timestamps` is set, and the `machine` names;
* the occurrence number, which counts identical commands earlier in the same task run.

A change to any of these produces a new key with no existing record, so the step runs.
`always`, `stream`, `expect`, `network`, `sockets` and `inline_shell_reason` are not part of the key:
they control how kizz runs or checks a step rather than what the command does.
Because `network` is not in the key, changing allow-lists, resolved DNS addresses, or DNS servers
([`--dns-server`](@/reference/command-line.md#dns-server) and `KIZZ_DNS_SERVERS`)
never invalidates a cached step, and cache hits perform no DNS lookups.
Kizz resolves hostnames only on a cache miss, right before starting the command, using an in-memory per-invocation name cache
(see [Names in rules](@/reference/starlark.md#names-in-rules)).
Hostnames queried through kizz's [DNS interception](@/reference/starlark.md#dns-lookups) are recorded with the step
(up to 1024 distinct names per command, plus an overflow count)
so [`kizz why`](@/reference/command-line.md#kizz-why) can display them, but DNS lookups, answers,
and servers are never part of the step key or cache check.
Task options are not part of the step key either.

Keys use the absolute directory of each task, not the directory where kizz started.
So building deep in a tree and then several directories higher reuses the results already built below.
Moving a project to a new path builds it again; relocatable caches are [planned](@/guide/planned.md).

## The cache check

<!-- rumdl-disable-next-line MD057 -->
![Flowchart showing step key lookup, parallel input validation, cache hit replay, pure-output restoration, and ptrace tracing on cache miss](../../diagrams/build-cache-lifecycle.png)

For a step with a record, kizz compares every recorded path with the file system, concurrently.
If everything matches, the step is a cache hit: `run()` returns the recorded exit status and output, and nothing runs.
If every difference is on a pure output of the step
(a regular file, directory, or symbolic link that the command wrote without reading, executing, listing,
or observing extended attributes on it),
kizz restores the missing or modified outputs from `<cache>/outputs/` instead of re-running the command, and reports `restored (N)`.
Read-write files (such as source files edited in place by a formatter) are never overwritten from the cache;
changing one re-runs the command.
If any input, read-write path, or tracked machine state differs, the step runs, and its explanation lists every difference.

A regular file that was read is compared like this:

* A different type, permissions or owner is a change, whatever the content.
* A different size is a change, found without hashing.
* The same size and the same metadata mean no change.
* The same size with different times, inode or device means maybe changed, so kizz hashes the file.
  If the hash is the same, the file is unchanged, and kizz stores its new metadata so the next check is fast.
* A file modified within two seconds of when its record was written is always hashed,
  because its metadata cannot prove that it is unchanged.

A file that was not read has no hash, so any change of its size or metadata is a change.
A listed directory is listed again and compared by its entries, in order.
Tools that restore modification times, such as `tar`, `rsync -t` or `cp -p`, still change the change time,
so kizz notices the files they rewrite.

## What makes a command run again

Each of these runs a command, and its explanation says which one did:

* never run: there is no record for this step;
* the task program changed: its block, or a named loaded module;
* the arguments changed, word by word;
* the environment changed: which variables were added, removed or changed, with their values only under `--verbose`;
* the working directory, `stdin`, capture mode, ignore patterns, `track` patterns, `timestamps` or `machine` changed;
* inputs changed: every changed path, first how the command used it, its [access kind](#access-kinds-of-a-changed-input),
  then what changed about it, and who last wrote it;
* the machine state that the step names changed, with each old and new value;
* the command is marked `always`;
* its task is marked `cache=never`;
* its task is marked `interactive`, so it is untraced and runs every time;
* `kizz run --no-cache` was given;
* the previous run could not be cached, and why.

`kizz build` shows the first of these on each line of a task or a step that ran, as one short status, such as `new`,
`changed (2 read, 1 probe)` or `always`: the kind of reason and at most counts, never a path or a name;
[the command-line reference](@/reference/command-line.md#output-of-a-build) lists every status.
The counts of `changed` are of the changed inputs by their summary access kind, described below.
`kizz build --verbose` prints the detail of each status under its line, `kizz build --explain` and `kizz why` the full explanation,
each path or name on its own line.

## Access kinds of a changed input

Every changed input of an explanation says first how the command used the path, and then what changed:

```text
ran because:
  2 inputs changed:
    read   `src/lib.rs`: content changed (hash differs); last written by something outside kizz
    probe  `/run/.containerenv`: metadata only, not read, so not hashed: inode 1234 → 5678, modified 1764756131.000000000 → 1764756463.000000000; last written by something outside kizz
```

The kinds are those that kizz [recorded](#what-kizz-records) for the path, with two more:

* `read` means the command read the content, and kizz compares it by a hash.
  `exec` means it ran the path as a program.
* `list` means it read a directory's entries, and the entry names which entries appeared, disappeared or changed type.
* `xattr` means it read or listed the extended attributes, and the entry names the attributes that changed.
* `probe` means it only checked that the path exists, or its metadata, and never read it.
  Kizz never hashed it, so the entry lists each field that differs, old and new: `size`, `modified`, `changed`, `inode`, `device`,
  `mode` and `owner`; times are seconds since the Unix epoch.
* `missing` means the command looked for the path and did not find it, and now it appeared.
* `write` is listed only for a path that the command also wrote, so that its change is the build's own doing,
  or for one that it only wrote.
* `unknown` means the record does not include an access kind for the path.

A path used several ways lists every kind, strongest first, such as `read+probe` or `read+write`, and the first is its summary kind,
which the status counts.
The order is `read`, `exec`, `list`, `xattr`, `probe`, `missing`, `write`, `unknown`.

A `probe` or a `missing` entry is not a `read`: the command never saw the content of that path.
A changed inode or modification time of a probed path, such as a container marker that is recreated at every boot,
makes the step run again even though the command only checked that the path exists.
That is often the case for an [ignore pattern](#ignore),
but only the user knows whether the command acts on that metadata or on the absence of a path.
Kizz reports the kind and never decides whether excluding a path is safe;
[the table of the access kinds](@/reference/command-line.md#access-kinds-and-excluding-a-path) says, for each kind,
what a change can mean for the command's result and what an ignore pattern for it gives up.

## Results that are not cached

Some results are never reused as cache hits in later builds and will re-run the next time they are reached.
The explanation reports why the previous run could not be cached
(unless `always`, `cache=never`, `interactive`, or `kizz run --no-cache` takes precedence because kizz checks those first).
Within one build, a later pass runs such a command again only if a path that it touched changed:

* a command that a signal killed, including an interrupted one;
* a run that the tracer reports as incompletely traced, such as one that changed the root directory or mounted a file system;
* a run that made a system call the tracer does not know, unless `kizz build --cache-unknown-syscalls` is given;
* a run in which something other than the command changed a file after the command first read it or ran it, a race;
  the explanation names each such file as `changed by something else while the command ran`;
* a command that could not start for a reason other than a missing or non-executable program.

Until such a path changes, a later pass of the build returns the same result, with `cached` set,
and a command that could not start fails its task again with the same error.
A run in which something other than the command changed a file it read gets a loud warning.
A command whose program is missing or not executable fails its task, and runs again once the program appears.
A tracer failure fails its task without writing a record, and later passes of the same build do not re-run that command.
The next build that reaches it decides as if that run had not happened: an older record of the step stays,
and is used again if its inputs match.

### A command that rewrites its own input

A command that reads or runs a file and then writes it in the same run, such as a tool that updates its own lock file, is cached:
self-modification is not a race.
Kizz decides whether such a file changed by its content alone,
comparing the hash before the command's first write of it with the hash after the run,
never by an open for writing or a touched timestamp.

* When every such file has the same content, nothing changed: the result is cached and triggers no extra pass.
* When the content of one changed, the result is recorded with the new state,
  and the step runs once more when a pass next reaches it, normally the next pass of the same build.
  If the second run leaves the file alone, or rewrites it with the same content, the build settles.
* If something else also changed the file between the command's read and its write, it is a race, and not cached.

The step's explanation lists such files, with the kinds `read+write`, or `exec+write` for a program:

```text
rewrote 2 of its own inputs:
  read+write  `mise.toml`: rewritten by this command, content changed; runs again next pass
  read+write  `mise.lock`: rewritten by this command with the same content
```

The run that follows has the status `changed (1 read)`, and its explanation says why:

```text
ran because:
  1 input changed:
    read+write  `mise.toml`: rewritten by this command, content changed; last written by this command on its previous run
      re-ran because `mise.toml` changed; this command writes that file and also reads it
```

A command that changes its own input on every run never settles:
[the kizz.md page](@/guide/kizz-md.md#execution-order-passes-and-failure-handling) says how a build stops then.

## Specifying caching

The user decides how each command is cached, with options of `run()`, a task option, and an option of `kizz run`.
The [Starlark reference](@/reference/starlark.md) lists every parameter.

### always

`run(..., always = True)` runs the command in every build that reaches it, for a command whose effect kizz cannot see,
such as an upload, a download or a notification.
It runs at most once per build, when a pass first reaches it, and later passes of that build reuse its result.
Its dependencies are still recorded, and if it rewrites files with the same content, the steps that read them stay cached.

```text
Upload  kizz.md:5  always  OK  0.4s
  step 1  echo uploading  OK  0.4s
```

### timestamps

`run(..., timestamps = True)` also counts a new modification or change time of a file or directory that the step read, ran,
listed or checked as a change, even when the content is the same.
It suits tools such as `tar` and `zip`, which store timestamps in what they write.
Access times, and the times of a symbolic link itself, are never compared.

### machine

The state of the machine and of the process that a command starts with can change what it does.
Kizz records it with every step, and `run(..., machine = [...])` names the parts that count as inputs of the step:

* `kernel`: the kernel release and version
* `limits`: every resource limit, soft and hard
* `affinity`: the CPUs the command may run on
* `memory`: the total and the available memory
* `filesystem`: the type and mount flags of the file system that holds the working directory
* `disk`: the size and free space of that file system

Available memory and free space change in almost every build, so a step that names `memory` or `disk` runs almost every time.
An unknown name fails the task.

### track

`run(..., track = [...])` lists `/proc` and `/sys` files whose content counts as an input of the step.
Kizz hashes a tracked file when it records the step and reads it again when it checks the cache.
The patterns take the same forms as `ignore`.

### ignore

`run(..., ignore = [...])` lists paths that are not recorded as dependencies of the step.
A pattern is a path, a glob, or a regular expression after `re:`, matched against absolute paths.
A relative glob is anchored at the task directory, and a leading `~/` means the caller's home directory.
Starlark variables make reusable sets, such as `GO_CACHE = ["~/.cache/go-build/**"]`.
`kizz why` reports how many accesses each step ignored.
Kizz adds exactly one exception of its own: the run directory's `.kizz.json`,
which is [never a dependency](@/reference/kizz-json.md#never-a-dependency) and which no pattern changes.

### cache=never

The task option `cache=never` makes every command of the task run in every build that reaches it, as if each had `always = True`:

```text
run `true` (step 1): its task is marked `cache=never`
```

No option makes such a command a cache hit.

### kizz run --no-cache

`kizz run --no-cache` runs every command of its task, even one that a cache hit would replay, and still records each result:

```text
run `echo hello, world` (step 1): `kizz run --no-cache` was given
```

There is no option that forces caching: a command marked `always`, or of a task marked `cache=never`, always runs.

## /proc and /sys

The files under `/proc` and `/sys` are kernel interfaces, and many of them change on every read.
Kizz records every access to them, so `kizz why` shows that a command used them, but by default they never run a step again.
Track the ones that matter with `track`.
Per-process paths such as `/proc/self` describe kizz when it checks the cache, not the command, so tracking them is rarely useful.

## Behavior kizz cannot see

Kizz assumes that a command does nothing it cannot observe: no dependence on time, randomness, the network, process IDs,
or anything else that is not a file access.
It also assumes that a command has no effect outside the files it writes, so a cache hit does not repeat an upload.
Mark a command that breaks either assumption with `always = True`.

* A traced command's IPv4 and IPv6 network calls are denied by default, because what comes back is an input kizz cannot see.
  The first one kills the command and stops the build, and the denied run stores nothing, so no result of it is ever cached.
  A command that needs the network gets an allow-list, [`network = [...]`](@/reference/starlark.md#allow-lists),
  of the destinations it reaches: kizz then denies anything else, the same way.
  `network = True` allows any traffic and checks nothing.
  Either way kizz records each connection, which `kizz why` lists, and caches the result as usual,
  so mark the command `always = True` too if what comes back changes.
  An [`untraced`](@/reference/starlark.md#untraced) command is not checked at all.
* Connections to Unix sockets follow [`sockets`](@/reference/starlark.md#sockets), not `network`: by default one is refused softly,
  failing with `ECONNREFUSED` without stopping the command or the build, and shows under `--verbose` and in observation reports;
  `sockets = True` or a list of patterns allows them, and a socket that the command's own processes bound is always allowed.
  The result is cached as usual, and `kizz why` lists the step's connections.
* A system call that the tracer does not know may have a meaning it cannot judge.
  Kizz warns about it by number, and the result is not cached unless `--cache-unknown-syscalls` is given.
* Devices, FIFOs and sockets are compared by type only, never by what they deliver.

## The learned order and .kizz.json

Besides the steps, the cache keeps the learned order of the tasks: which task consumed what another task wrote,
so that the next build runs the producer first.
The cache is not portable and is not committed, so a successful `kizz build` also saves that order in `.kizz.json`,
in the directory where it runs.
The file carries the order to a build without a cache, such as a fresh CI run, which then needs no extra passes to find it.
Where the cache has learned the order of a task, the cache wins; the file is only a hint, and never fails a build.

Kizz's own read and write of the file are not traced, so they are never a step's inputs.
The `.kizz.json` of the directory where kizz runs is never a dependency of any step or task either, in every target:
every access to it is left out of the step's record and counted with the step's ignored accesses,
a command's write of it makes no last writer and no edge of the learned order, a task program's write of it fails the task,
because kizz owns it, and the listing of that directory, recorded and compared, leaves out its entry.
So its appearing, changing or disappearing never makes a task run again.
The rule is not configurable: no option, no `kizz.md` setting and no [ignore pattern](#ignore) turns it on or off.
A `.kizz.json` in any other directory, a subdirectory of the directory where kizz runs included, is an ordinary file.
[The .kizz.json file](@/reference/kizz-json.md) describes the file,
and [recommended usage](@/guide/recommended-usage.md#other-good-habits) how to use it.

## The cache identity

The cache is not portable: it belongs to the machine and the user that created it.
When kizz creates the database, it stamps it with the host name, the user's credentials, the umask,
the machine architecture and the CPU model.
If any of them differs later, kizz refuses to use the cache, names each value that differs, and exits with status 2.
`kizz cache reset --all` still wipes such a cache, and a different cache, set with `KIZZ_CACHE_DIR`, avoids the conflict.

## Builds that share the cache

<!-- rumdl-disable-next-line MD057 -->
![Diagram showing concurrent builds cloning the cache database, running lock-free in parallel, and merging journals back under a brief lock](../../diagrams/cache-clone-merge.png)

Several builds and runs can use one cache at the same time, and none waits for another to finish.
Each holds the cache lock only for moments: at its start, to copy the cache database into a clone of its own, and at its end,
to merge its clone back.
While its tasks run, a build reads and writes only its clone of the cache database,
so a build starts from everything that was merged before it began;
the fetched content and the stored outputs stay shared at the cache's root.
When another command holds the lock, kizz says which process it waits for.

The merge follows one rule: for each entry that the build wrote, the newest result wins,
whether it is the build's own or one that another build merged in the meantime.
A step record wins or loses whole, and an entry under a path that `kizz cache reset` reset after the build began is dropped.
A wrong pick costs only a rerun, never a wrong result,
because a step record is reused only when every input it recorded still matches the disk.

* A build's or a run's results show in `kizz why`, and reach other builds and runs, once it has merged.
* A build interrupted with Ctrl-C still merges.
  A build that was killed or crashed leaves its clone, and the next build or run merges it.
* A merge that fails leaves the build's exit status alone and prints, on standard error,
  `this run's results were not merged into the cache yet:` and the reason; later builds and runs try again, three times in all,
  and a clone of a cache that was since wiped with `kizz cache reset --all` is dropped with a notice.
* `kizz cache clean` and `kizz cache reset` wait until no build or run is live.

The cache does not make two builds in the same worktree safe: their commands still overwrite each other's files.
[The clone and the merge](@/reference/command-line.md#the-clone-and-the-merge) gives every rule.

## Fetched content

Remote modules and the files that `fetch()` brings in are kept in the fetch store, a part of the cache,
with the same [cache identity](#the-cache-identity) as every other record:

* A source record for each canonical URL holds what kizz last fetched from it: its content, its revision,
  what the next check compares, and when it was last checked successfully.
  There is one record per URL, with the latest content only.
* The content itself is kept in files in the cache directory, named by their hash, so content that several sources share,
  or that a build needs again, is stored once.
* Each git remote has one bare, partial repository in the cache, which holds the commits and directories that kizz fetched,
  and the content only of the files that builds used.
  It keeps one ref under `refs/kizz/` for each commit that kizz fetched, so that git keeps that commit.
  These refs accumulate: `kizz cache clean` and a path reset keep the repositories, and only `kizz cache reset --all` removes them.
* A mirror that is not vendored has a destination record: the files it wrote and the directories it created.

A source is checked upstream once per build: the first use of it in a build asks upstream, and every later use in that build,
by another task or in a later pass, reuses that answer, so one build sees one version of each source.
A [`ttl`](@/reference/starlark.md#ttl-1) can skip the check while an earlier one is recent,
and a source pinned to a full commit ID or a `sha256` is never checked again once stored.
Kizz writes a fetched file into the project only when its content differs, so a command that reads it is cached as usual,
and runs again only when the file changes.
Fetched content belongs to this cache: it cannot be copied from another machine.

An offline build, [`--offline`](@/reference/command-line.md#offline), asks no upstream,
so it works only with content that was fetched before into this cache; with a new or emptied cache,
a fetched file or mirror is used as it is in the project
(a file with `sha256=` is checked against the hash: a match is used with no warning, a mismatch fails naming both hashes;
a vendored tree is still checked against its `.kizz.vendor`), and otherwise it is used unverified, with a warning;
a remote module cannot be loaded.
`--offline` does not change how commands are cached, and neither blocks nor allows a command's own network access,
which [`network`](@/reference/starlark.md#network) governs.
[Working offline](@/guide/fetching.md#working-offline) shows the details.

## Cleaning up the cache

The cache only grows during builds.
These commands clean it up; they change cache entries only, never project files,
except for the one case of [mirrors](#cleaning-up-mirrors) below.
`kizz cache clean` and `kizz cache reset` wait until no build or run is live, delete unread what crashed builds left behind,
and compact the cache when they are done.

* `kizz cache clean` removes the entries about files and dependencies that existed when kizz recorded them but no longer exist.
  A step record that depends on such a file is removed as a whole.
  A dependency on a file that was already missing when kizz recorded it is kept, because it is still valid.
  It asks for no confirmation, because the worst case is a rebuild.
  It also removes the fetched content that no source record references, the temporary files left in the fetch store,
  and the destination records of mirrors whose directory no longer exists, and keeps the source records,
  their content and the git repositories.
* `kizz cache reset [path]` wipes every entry for the tasks under the path, which defaults to the current directory,
  their recorded fetches included, and the destination records of the mirrors under it.
  It keeps the source records, the fetched content and the git repositories, which builds share by URL.
* `kizz cache reset --all` wipes the whole cache, the fetch store and the git repositories with their `refs/kizz/` refs included.
* `kizz cache optimize` merges what crashed builds and runs left behind, then compacts the cache database,
  which frees the space of deleted entries and makes it faster to read.
  It runs while builds are live, and prints, for example, `cache optimized: 4 tables → 1, 16.1 MB → 15.8 MB, 0.21s`.
  Builds compact the cache on their own from time to time, so it is rarely needed.

Both resets show what they will remove and ask for confirmation first.
`--yes` skips the question, and without a terminal a reset refuses to run unless `--yes` is given.

```text
checked 7 recorded paths; 0 no longer exist
nothing to remove: no cache entry is about a file that no longer exists
```

### Cleaning up mirrors

A mirror that `fetch()` keeps in the project has a destination record in the cache:
the files it wrote and the directories it created.

* `kizz cache clean` removes the destination record of a mirror whose directory no longer exists,
  and the fetched content that no source record references; it never touches the project.
* `kizz cache reset [path]` removes the destination records of the mirrors at the path and under it,
  and keeps the source records and the fetched content, which builds share by URL.
  `kizz cache reset --all` removes them all with the rest of the cache.

A reset that removes the record of a mirror whose files are still in the project would leave them untracked,
so it asks you to choose, and it lists each such mirror and its files that changed since they were fetched:

* `--remove-mirrors` deletes only the mirror's recorded files, changed ones included,
  and the directories that the fetch created and that end up empty.
  A file that no fetch wrote stays, with the directories that hold it.
  It never deletes a path below a symbolic link or below anything else that is not a real directory.
  A record that holds a path that is not a valid mirror path, such as an absolute one or one with `..`,
  stops the reset with status 2 before anything is deleted or removed, and the message names those paths.
  When a file cannot be deleted, the reset stops with status 2, says what it already deleted, and removes no entry.
  This is the one case where a cache command changes project files.
* `--keep-mirrors` leaves the files in place, untracked.
  The next build that fetches there adopts the files that hold upstream's content, overwrites the others,
  and stops at a file that upstream does not have.
* On a terminal without either option, the question asks whether to leave the mirrored files untracked,
  and "no" cancels the whole reset.
* With `--yes`, or without a terminal, one of the options is required.

Vendored trees and files fetched one at a time have no destination record, so no reset touches them.
A cache of another machine, user or schema version is wiped without a mirror option, and `--remove-mirrors` is refused for it,
because its paths describe another machine.
The [command-line reference](@/reference/command-line.md#kizz-cache-reset) gives every rule.

## Explanations

Kizz says why it ran each command, so nobody has to guess why something keeps rebuilding.

* `kizz build` prints a short status for each task and command that ran, and `--explain` prints the full reasons,
  for cached commands too, one path or name to a line.
* `--verbose` also lists the cached commands, prints the detail of each status under its line, at most 20 entries of a list,
  and shows the values of changed environment variables.
* `kizz why [path]` prints the reasons that the most recent build stored, for the tasks under the path,
  once that build has [merged](#builds-that-share-the-cache) its results.
  It also lists each step's untracked `/proc` and `/sys` accesses, its connections, its ignored accesses,
  and the system calls it made that the tracer does not know.
  Under each step's ending, one line gives the history of the step's record: how often it was restored from the cache and when last,
  and how often it ran, when last, and how long it took.
  That line is the record's history, not this build's verdict:
  a step that ran in this build can still say `cached; 3 hits` from earlier builds, and the line after it says what this build did.

When a step runs again because of a file that it, or another step, writes on every build, the explanation says so.
A step that runs again in consecutive builds for the same self-inflicted reason gets a loud warning,
so that you can decide whether an `ignore` pattern belongs there.
