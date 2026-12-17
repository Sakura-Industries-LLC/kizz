// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

#import "theme.typ": *

#show: diagram-page.with(width: 720pt)

#title-bar(
  "How kizz checks, restores, and traces a run() step",
  subtitle: "Two-phase lookup: step key match followed by parallel validation of every previously observed path.",
)

#grid(
  columns: (1fr, auto, 1.25fr, auto, 1.35fr),
  align: horizon,
  column-gutter: 6pt,
  node-box(
    "1. Task calls run()",
    body: [Computes step key from program hash, cwd, args, env, `stdin`, `ignore`, `track`, and `machine`.],
    fill: slate-fill,
    stroke-color: slate-stroke,
    title-color: slate-ink,
  ),
  arrow-right(color: blue-stroke),
  node-box(
    "2. Step key lookup",
    body: [Checks the cache clone for an existing record under this step key.],
    fill: blue-fill,
    stroke-color: blue-stroke,
    title-color: blue-ink,
  ),
  arrow-right(color: blue-stroke),
  node-box(
    "3. Parallel input check",
    body: [Compares recorded paths concurrently: fast size/metadata check, falling back to BLAKE3 hash.],
    fill: blue-fill,
    stroke-color: blue-stroke,
    title-color: blue-ink,
  ),
)

#v(4pt)
#arrow-down(label: "Outcome of key lookup & input validation", color: slate-stroke, height: 18pt)
#v(4pt)

#grid(
  columns: (1fr, 1fr, 1.25fr),
  column-gutter: 10pt,
  node-box(
    "Cache hit",
    body: [
      All inputs and outputs match.
      #v(4pt)
      • Replays saved exit code and output \
      • Runs no command and performs no DNS lookup
    ],
    fill: green-fill,
    stroke-color: green-stroke,
    title-color: green-ink,
  ),
  node-box(
    "Pure outputs restored",
    body: [
      Inputs match; only pure outputs are missing or altered.
      #v(4pt)
      • Restores files from `<cache>/outputs/` \
      • Reports `restored (N)` without re-running
    ],
    fill: purple-fill,
    stroke-color: purple-stroke,
    title-color: purple-ink,
  ),
  node-box(
    "Cache miss  →  Trace & record",
    body: [
      No record, or an input / read-write path changed.
      #v(4pt)
      • Runs command under `ptrace` + seccomp-BPF \
      • Records accesses, saves pure outputs, updates learned order
    ],
    fill: amber-fill,
    stroke-color: amber-stroke,
    title-color: amber-ink,
  ),
)
