// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

#import "theme.typ": *

#show: diagram-page.with(width: 720pt)

#title-bar(
  "Remote modules, fetching, mirroring, and vendoring",
  subtitle: "All remote sources flow through a single cache-backed freshness gate before touching the project tree.",
)

#grid(
  columns: (1.05fr, auto, 1.15fr, auto, 1.45fr),
  align: horizon,
  column-gutter: 6pt,
  node-box(
    "Upstream sources",
    body: [
      • `https://` / `http://` \
      • `github://` (single file) \
      • `git+https://`, `git+ssh://`, `git+file://` \
      • `s3://` (file or prefix)
      #v(3pt)
      Not restricted by `run(..., network=...)`.
    ],
    fill: slate-fill,
    stroke-color: slate-stroke,
    title-color: slate-ink,
  ),
  arrow-right(color: blue-stroke),
  node-box(
    "Freshness gate & Fetch Store",
    body: [
      Checked at most once per build:
      #v(3pt)
      • Immutable SHA / `sha256` → cached forever \
      • `ttl` fresh or `--offline` → reuse cache \
      • Outage → `on_failure` (`fail`, `warn`, `reuse`)
    ],
    fill: blue-fill,
    stroke-color: blue-stroke,
    title-color: blue-ink,
  ),
  arrow-right(color: green-stroke),
  stack(
    dir: ttb,
    spacing: 5pt,
    node-box(
      "Remote load()",
      body: [Evaluated from cache; hashed into the task program.],
      fill: purple-fill,
      stroke-color: purple-stroke,
      title-color: purple-ink,
    ),
    node-box(
      "fetch() single file or mirror",
      body: [Writes only changed files into Git-ignored paths; tracked in cache.],
      fill: green-fill,
      stroke-color: green-stroke,
      title-color: green-ink,
    ),
    node-box(
      "fetch(..., vendor=True)",
      body: [Commits tree + `.kizz.vendor` SHA-256 manifest; works offline with an empty cache.],
      fill: amber-fill,
      stroke-color: amber-stroke,
      title-color: amber-ink,
    ),
  ),
)
