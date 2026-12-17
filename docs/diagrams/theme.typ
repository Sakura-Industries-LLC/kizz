// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

// Shared palette, typography, and drawing helpers for kizz documentation diagrams.
// Pure Typst (no external packages) so diagrams compile offline with `typst compile`.

#let bg-card = rgb("#f8fafc")
#let border-card = rgb("#cbd5e1")
#let ink = rgb("#1e293b")
#let muted = rgb("#475569")

#let blue-fill = rgb("#eff6ff")
#let blue-stroke = rgb("#2563eb")
#let blue-ink = rgb("#1e3a8a")

#let green-fill = rgb("#ecfdf5")
#let green-stroke = rgb("#059669")
#let green-ink = rgb("#064e3b")

#let amber-fill = rgb("#fffbeb")
#let amber-stroke = rgb("#d97706")
#let amber-ink = rgb("#78350f")

#let red-fill = rgb("#fef2f2")
#let red-stroke = rgb("#dc2626")
#let red-ink = rgb("#7f1d1d")

#let slate-fill = rgb("#f1f5f9")
#let slate-stroke = rgb("#64748b")
#let slate-ink = rgb("#334155")

#let purple-fill = rgb("#f5f3ff")
#let purple-stroke = rgb("#7c3aed")
#let purple-ink = rgb("#4c1d95")

#let diagram-page(width: 720pt, body) = {
  set page(
    width: width,
    height: auto,
    margin: 14pt,
    fill: bg-card,
  )
  set text(
    font: ("DejaVu Sans", "Liberation Sans", "Noto Sans"),
    size: 9.5pt,
    fill: ink,
  )
  show raw: set text(
    font: ("DejaVu Sans Mono", "Liberation Mono", "Noto Sans Mono"),
    size: 8.5pt,
  )
  body
}

#let title-bar(title, subtitle: none) = {
  block(below: 10pt)[
    #text(size: 12pt, weight: "bold", fill: ink)[#title]
    #if subtitle != none [
      \ #text(size: 8.5pt, fill: muted)[#subtitle]
    ]
  ]
}

#let node-box(
  title,
  body: none,
  fill: blue-fill,
  stroke-color: blue-stroke,
  title-color: blue-ink,
  width: 100%,
) = {
  block(
    width: width,
    fill: fill,
    stroke: 1.2pt + stroke-color,
    radius: 6pt,
    inset: (x: 9pt, y: 7pt),
  )[
    #set par(leading: 0.55em)
    #text(weight: "bold", size: 9pt, fill: title-color)[#title]
    #if body != none [
      #v(2pt)
      #text(size: 8.2pt, fill: ink)[#body]
    ]
  ]
}

#let pill(label, fill: slate-fill, stroke-color: slate-stroke, text-color: slate-ink) = {
  box(
    fill: fill,
    stroke: 0.9pt + stroke-color,
    radius: 99pt,
    inset: (x: 7pt, y: 2.5pt),
  )[#text(size: 7.8pt, weight: "bold", fill: text-color)[#label]]
}

#let arrow-right(label: none, color: slate-stroke, width: 28pt) = {
  align(center + horizon)[
    #if label != none [
      #text(size: 7.5pt, fill: muted)[#label]
      #v(-2pt)
    ]
    #box(width: width, height: 12pt)[
      #place(left + horizon, line(start: (0pt, 0pt), end: (width - 5pt, 0pt), stroke: 1.4pt + color))
      #place(right + horizon, polygon(
        fill: color,
        (0pt, -3.8pt),
        (6.5pt, 0pt),
        (0pt, 3.8pt),
      ))
    ]
  ]
}

#let arrow-down(label: none, color: slate-stroke, height: 18pt) = {
  align(center)[
    #stack(
      dir: ltr,
      spacing: 5pt,
      box(width: 10pt, height: height)[
        #place(top + center, line(start: (0pt, 0pt), end: (0pt, height - 5pt), stroke: 1.4pt + color))
        #place(bottom + center, polygon(
          fill: color,
          (-3.8pt, 0pt),
          (3.8pt, 0pt),
          (0pt, 6.5pt),
        ))
      ],
      if label != none {
        align(horizon, text(size: 7.8pt, fill: muted)[#label])
      },
    )
  ]
}

#let lane(title, accent: blue-stroke, bg: white, body) = {
  block(
    width: 100%,
    fill: bg,
    stroke: (left: 3.5pt + accent, rest: 0.8pt + border-card),
    radius: 6pt,
    inset: (x: 11pt, y: 9pt),
  )[
    #text(size: 9.5pt, weight: "bold", fill: ink)[#title]
    #v(6pt)
    #body
  ]
}
