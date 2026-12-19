# Agent guide for kizz

Kizz is a Linux build engine written in Rust. [architecture.md](architecture.md) is the approved spec: it records every decision,
and its "Implementation plan" section defines the phases in order.
Implement it as written, and raise anything it leaves open instead of guessing.

## Quality gate

Kizz has no Justfile: it builds itself with the build tasks that [kizz.md](kizz.md) defines.
Run `kizz build fix ci` from the worktree after your last edit.
It must pass.
It is the only gate, and no other command stands in for it.
With a kizz built from this tree, its last line says how the build ended,
such as `build failed: 40 tasks, 1 failed, 3 ran, 37 cached  2m05s`; the block of each failing task comes before it,
with the last 40 lines of its output, and `kizz why <name>` shows that task's whole output.
Use `./bootstrap.sh` to build and install kizz and its pinned tools on a new checkout.
Kizz builds with itself, so the gate runs the installed kizz.
When a change to kizz is needed for the gate to pass,
because the build tasks use a new feature or the installed kizz is otherwise too old for the worktree,
run `./bootstrap.sh` from the worktree first, so that the installed kizz is built from the worktree, and then run the gate.

* `kizz run sort-dictionary` sorts `.config/dictionaries/project.dic` case-insensitively and removes duplicates.
* `kizz build fix` runs the automated fixers.
* `kizz build ci` checks dictionary order and formatting, runs lints and tests, builds docs,
  checks dependency policy and builds release binaries.

Cargo can refresh `Cargo.lock` during builds, and `Cargo.lock` is committed.
Tasks can load settings from the optional root `.env`.
It holds one machine's settings, so never commit it.
If a seccomp filter refuses calls before kizz's tracer sees them, `KIZZ_TEST_SKIP_BLOCKED_SYSCALLS=1` there skips their checks.

## Rules

* Every Rust source file, `build.rs` and tests included, starts with this header, above any `//!` documentation:
  `// Copyright (c) 2026 Sakura Industries LLC.`, then `//`, then `// SPDX-License-Identifier: AGPL-3.0-only`.
* Every file under `stdlib/` is licensed under Apache-2.0, not AGPL-3.0-only,
  so it starts with `# Copyright (c) 2026 Sakura Industries LLC.`, then `#`, then `# SPDX-License-Identifier: Apache-2.0`.
* Every file under `crates/kizz/skill/` is licensed under Apache-2.0, not AGPL-3.0-only, and has no AGPL header:
  a skill there carries `license: Apache-2.0` in its frontmatter,
  then `<!-- Copyright (c) 2026 Sakura Industries LLC. SPDX-License-Identifier: Apache-2.0 -->` after the frontmatter.
* `.agents/skills/kizz/SKILL.md` is also Apache-2.0: it is the stub that `kizz skill --install .agents/skills` writes,
  and it is never edited by hand.
  After a change of `crates/kizz/skill/stub.md`, run that command again with `--force`.
  An agent that works on a `kizz.md`, the build or a kizz error runs `kizz skill` first.
* Add spelling words only by appending lines to `.config/dictionaries/project.dic`, one canonical form per line.
  Never sort or rewrite the file by hand; the build task sorts it and removes duplicates.
* Tests never use the real cache: every test that runs the engine
  or the `kizz` binary sets `KIZZ_CACHE_DIR` to a temporary directory and gives each child process an explicit environment.
* Tests never use the real network: `kizz-core` tests use the fake fetcher of `kizz-fetch`,
  and the tests of `kizz-fetch-net` and the end-to-end tests of the `kizz` crate use loopback servers that they start
  and local repositories that they create, reached through `git+file://`.
* The documentation site in `docs/` is a Zola site, whose pages link to each other with `@/` links.
  Its build output, `docs/public/`, is ignored by Git.
