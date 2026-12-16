+++
title = "The .kizz.json file"
weight = 7
+++

This page describes `.kizz.json`, the file in which kizz keeps the build order that it learned, with the project.

## Purpose

Kizz learns the order of the tasks as it builds: a task that consumed what another task wrote runs after it.
The cache holds that learned order, but the cache is not committed, so a build without one, such as a fresh CI run,
would rediscover the order over extra passes, in which a task can fail until the task that writes what it needs has run.
`.kizz.json` preloads kizz with what it would otherwise discover, starting with the learned build order.

The file is not configuration: kizz generates and rewrites it, and nothing in it is edited by hand.
It is only a hint.
An invalid file or section is ignored with a warning, and the file never fails a build.

## One directory

`kizz build` reads and writes only the `.kizz.json` of the directory where it runs, the current directory, where discovery starts.
A file of that name in a subdirectory is never read, since the order of the tasks depends on where the build starts:
a build in `crates/` uses `crates/.kizz.json`.
A project commits the file of the directory where its CI runs.

Only `kizz build` reads or writes the file.
`kizz run` runs one task and neither reads nor writes it, and `kizz list`, `kizz why`, `kizz cache clean`, `kizz cache reset`,
`kizz cache optimize` and `kizz execute` never read, write or delete it.
A file named `kizz.preload.json`, an earlier name of this file, is neither read nor removed: it is an ordinary file.

## Never a dependency

The `.kizz.json` in the directory where kizz runs is never a dependency of any step or task.
Because `kizz build` rewrites it, a task that lists or probes the build directory would otherwise re-run on every update.

* Every access to it (read, probe, write, or xattr) is excluded from step records and counted as an ignored access in `kizz why`.
* Task programs may not write to it: kizz owns it.
  Attempting to write, create, or remove it via `fs.write()`, `fs.write_json()`, `fetch()`,
  or a mirror fails the task without modifying the file—regardless of how the path is spelled
  (relative, `./`, `..`, absolute, or symlink), and even if the written content matches what is already on disk.
* Command writes to it are neither blocked nor recorded, and do not create a last-writer entry or ordering edge.
* Directory listings of the build directory omit `.kizz.json` both when recording and when checking the cache.

As a result, creating, modifying, or deleting `.kizz.json` never invalidates a step or task.
This applies to `kizz build` and `kizz run`; `kizz execute` does not record dependencies and reports every path touched,
including `.kizz.json`.

This behavior is built in and cannot be toggled by CLI flags, `kizz.md` options,
or [`ignore`](@/reference/starlark.md#ignore) patterns.
A `.kizz.json` in any other directory (including subdirectories) is treated as an ordinary file.

A task that explicitly tracks timestamps can still observe changes to the run directory's own timestamps
when kizz replaces the file.

## Format

The top-level format is 1.
The `order` section uses format 2 and stores a task list for each tag combination
(joined with `+` in the JSON key, matching the order passed to `kizz build`):

```json
{
  "$format": 1,
  "order": {
    "$format": 2,
    "targets": {
      "ci": ["kizz.md#rustdoc", "kizz.md#site"],
      "fix": ["kizz.md#rustfmt"],
      "fix+ci": ["kizz.md#rustfmt", "kizz.md#rustdoc", "kizz.md#site"]
    }
  }
}
```

`ci`, `fix`, and `fix+ci` (from `kizz build fix ci`) each have their own entry.
Kizz deduplicates repeated tags while preserving their order, so `ci+fix` is stored separately from `fix+ci`.

## Task identity

An identity is the path to the task's `kizz.md` (relative to the build directory), followed by `#` and the task's name.

## Reading

Kizz reads the list for the current tag combination.
It skips missing or ambiguous identities and uses the first occurrence when an identity repeats.
An invalid file or section gives a warning.
An older order section containing unscoped edges is replaced when kizz next saves a learned list.

## The cache first

The list supplies ordering hints for selected tasks whose dependencies the cache has yet to learn for that expression.
Cached dependencies for that expression take precedence, and kizz skips any hint that would create a cycle.

## Writing

After a successful build that selected tasks, kizz saves their order from the cache's learned dependencies.
Producers come before consumers, and independent tasks follow discovery order.
Each task appears once.
When dependencies form a cycle, the scheduler resolves it in discovery order.

Kizz updates only the list for the expression just built.
It preserves the other lists, unknown ordinary top-level keys and newer formats.
If the current list matches what is already saved, kizz leaves the file untouched.

## Options

Two options of [`kizz build`](@/reference/command-line.md#kizz-build) change how it uses the file:

* [`--no-preload`](@/reference/command-line.md#no-preload) does not read the file for the order, and reports nothing about it.
  A build that succeeds still saves the file, with each task's order from the cache alone.
* [`--no-save-preload`](@/reference/command-line.md#no-save-preload) never writes the file.
  It is recommended in CI, so that a build never changes the checkout.

[Recommended usage](@/guide/recommended-usage.md#other-good-habits) shows how to use them.

## JSON Schema

The file's JSON Schema, in the 2020-12 dialect,
is published at <https://sakura-industries-llc.github.io/kizz/schemas/kizz.schema.json>,
the address that the file's `$schema` names, so an editor that follows `$schema` validates and documents the file.
The schema marks every property read-only, describes format 1, and accepts newer formats, unknown sections and unknown `$` keys.
