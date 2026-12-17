// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

#import "theme.typ": *

#show: diagram-page.with(width: 700pt)

#title-bar(
  "Negative space vs. positive space",
  subtitle: "Traditional build tools ask you to declare every input; kizz observes everything and lets you carve out noise.",
)

#lane(
  "Negative space  (Make, Bazel, Moon, Turborepo)",
  accent: red-stroke,
  grid(
    columns: (1fr, auto, 1.35fr, auto, 1.15fr),
    align: horizon,
    column-gutter: 6pt,
    node-box(
      "Empty graph",
      body: [Starts knowing nothing about what commands read or probe.],
      fill: slate-fill,
      stroke-color: slate-stroke,
      title-color: slate-ink,
    ),
    arrow-right(color: red-stroke),
    node-box(
      "Manual declarations",
      body: [Human or AI agent guesses and lists every file, config, and transitive input.],
      fill: amber-fill,
      stroke-color: amber-stroke,
      title-color: amber-ink,
    ),
    arrow-right(color: red-stroke),
    node-box(
      "Missed input = stale cache",
      body: [Any undeclared read or probe silently reuses an outdated result.],
      fill: red-fill,
      stroke-color: red-stroke,
      title-color: red-ink,
    ),
  ),
)

#v(8pt)

#lane(
  "Positive space  (kizz)",
  accent: green-stroke,
  grid(
    columns: (1fr, auto, 1.35fr, auto, 1.15fr),
    align: horizon,
    column-gutter: 6pt,
    node-box(
      "Full syscall trace",
      body: [Linux `ptrace` + seccomp-BPF watches every process in the command tree.],
      fill: blue-fill,
      stroke-color: blue-stroke,
      title-color: blue-ink,
    ),
    arrow-right(color: green-stroke),
    node-box(
      "Every touched path recorded",
      body: [Reads, `exec`, directory listings, `stat` probes, missing paths, writes, and sockets.],
      fill: blue-fill,
      stroke-color: blue-stroke,
      title-color: blue-ink,
    ),
    arrow-right(color: green-stroke),
    node-box(
      "Carve out noise with ignore=[]",
      body: [Exclude disposable tool caches; `kizz why` shows exact ground truth for any re-run.],
      fill: green-fill,
      stroke-color: green-stroke,
      title-color: green-ink,
    ),
  ),
)
