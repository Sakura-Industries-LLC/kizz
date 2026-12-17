// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

#import "theme.typ": *

#show: diagram-page.with(width: 720pt)

#title-bar(
  "Concurrent builds on a shared cache (clone & merge)",
  subtitle: "Each invocation works on a private database clone so parallel builds never block each other while tasks run.",
)

#grid(
  columns: (1fr, auto, 1.45fr, auto, 1fr),
  align: horizon,
  column-gutter: 6pt,
  node-box(
    "1. Brief lock & clone",
    body: [
      Takes `kizz.lock` briefly to snapshot `<cache>/db` into `<cache>/clones/<id>/` via reflink, hard-link, or copy.
      #v(3pt)
      Releases `kizz.lock`.
    ],
    fill: blue-fill,
    stroke-color: blue-stroke,
    title-color: blue-ink,
  ),
  arrow-right(color: blue-stroke),
  block(
    width: 100%,
    fill: white,
    stroke: (dash: "dashed", paint: green-stroke, thickness: 1.2pt),
    radius: 6pt,
    inset: 8pt,
  )[
    #text(size: 8.5pt, weight: "bold", fill: green-ink)[2. Lock-free parallel execution]
    #v(5pt)
    #node-box(
      "Build A  (private clone A)",
      body: [Reads & journals step records locally.],
      fill: green-fill,
      stroke-color: green-stroke,
      title-color: green-ink,
    )
    #v(5pt)
    #node-box(
      "Build B  (private clone B)",
      body: [Runs concurrently without waiting for Build A.],
      fill: green-fill,
      stroke-color: green-stroke,
      title-color: green-ink,
    )
    #v(5pt)
    #align(center)[
      #pill("Shared content-addressed: <cache>/outputs/ & <cache>/fetch/", fill: slate-fill, stroke-color: slate-stroke, text-color: slate-ink)
    ]
  ],
  arrow-right(color: purple-stroke),
  node-box(
    "3. Brief lock & merge",
    body: [
      Re-acquires `kizz.lock` on exit.
      #v(3pt)
      Replays clone journal into canonical `<cache>/db` (newest UUIDv7 stamp wins) and deletes the clone.
    ],
    fill: purple-fill,
    stroke-color: purple-stroke,
    title-color: purple-ink,
  ),
)

#v(6pt)
#align(center)[
  #text(size: 8pt, fill: muted)[
    If a build crashes before merging, the next build or run automatically recovers its orphaned clone.
    Give each parallel build its own Git worktree.
  ]
]
