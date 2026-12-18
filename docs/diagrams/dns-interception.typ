// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

#import "theme.typ": *

#show: diagram-page.with(width: 740pt)

#title-bar(
  "DNS interception and network allow-list enforcement",
  subtitle: "Kizz intercepts port 53 so hostname rules work reliably even when CDN or GitHub IPs rotate.",
)

#align(center)[
  #node-box(
    "Traced command process tree  (ptrace + seccomp-BPF)",
    body: [Intercepts `connect`, `sendto`, `sendmsg`, `sendmmsg`, and DNS reply `recv*` calls.],
    fill: slate-fill,
    stroke-color: slate-stroke,
    title-color: slate-ink,
    width: 68%,
  )
]

#v(4pt)
#arrow-down(label: "Syscall destination classification", color: slate-stroke, height: 18pt)
#v(4pt)

#grid(
  columns: (1.25fr, 1fr, 1.15fr),
  column-gutter: 10pt,
  node-box(
    "Plain DNS  (UDP / TCP port 53)",
    body: [
      Destination rewritten to kizz's per-command loopback DNS endpoint (`127.0.0.1` / `[::1]`):
      #v(4pt)
      • `network=False` → replies `REFUSED`, records name \
      • `network=[...]` → answers allowed hostnames from kizz's name cache and adds IPs to the live allow-list; other names get `REFUSED` \
      • `network=True` / `execute` → forwards & records names
    ],
    fill: blue-fill,
    stroke-color: blue-stroke,
    title-color: blue-ink,
  ),
  node-box(
    "Bypass paths  (soft-refused)",
    body: [
      Calls that would bypass port-53 interception:
      #v(4pt)
      • Port 853 (DNS over TLS / QUIC) \
      • Unix sockets that `sockets` does not allow, such as those of `systemd-resolved` and `nscd` (which `execute` always refuses)
      #v(4pt)
      Returns `ECONNREFUSED` without killing the command, so glibc falls back to plain DNS on port 53.
    ],
    fill: amber-fill,
    stroke-color: amber-stroke,
    title-color: amber-ink,
  ),
  node-box(
    "All other IPv4 / IPv6 traffic",
    body: [
      Checked against the step's live allow-list (protocol, IP / CIDR, port):
      #v(4pt)
      • *Allowed* → call proceeds normally \
      • *UDP port 0* → route probe allowed (socket shut down for writing) \
      • *Denied* → `EACCES`, process tree killed, build stops
    ],
    fill: green-fill,
    stroke-color: green-stroke,
    title-color: green-ink,
  ),
)
