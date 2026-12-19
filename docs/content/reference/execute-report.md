+++
title = "The kizz execute report"
weight = 3
+++

This page describes the report written by `kizz execute` and `kizz run --output` in every format, along with every JSON field.

## Overview

Reports default to text (or JSON with `--json`) and to hierarchical mode (or compact mode with `--compact`).
All four combinations are built from the same observations.

* `kizz execute` writes a report for the single command it runs, as described in [the command line](@/reference/command-line.md).
* `kizz run --output` writes a report for the task's commands in execution order, plus the task program's own file accesses.
  Each executed command is the root of its own process tree; cached commands are listed as cached without processes or observations.

A report aggregates everything the tracer observed: each path appears once within its scope,
with all of its access kinds and outcomes.
Every observation is included, including `/proc` and `/sys`; build `ignore` patterns and other build rules do not apply.
If the output file already exists, kizz truncates and overwrites it in place so its file identity stays the same.
If it does not exist, kizz creates a hidden temporary file in the same directory and renames it into place.
See [Observing a command](@/guide/execute.md) for a guide to reading reports.

Both text and JSON formats follow these ordering rules:

* Commands appear in execution order, and each command's processes appear in the order they started.
* Processes are numbered sequentially from 1 across the entire report,
  so each number uniquely identifies one process of one command.
* A process's programs appear in the order the process ran them.
* Paths are sorted, and each path's access kinds appear in the order `read`, `probe`, `list`, `write`, `exec`, `xattr`.
* Connections are sorted by kind, then by address, path, or name.
* A command's incomplete-trace reasons are deduplicated and sorted by process, then by kind, syscall number, and detail.

## Access kinds

Each observation records the ways a path was accessed:

* `read`: the path's content was read.
* `probe`: the path's existence or metadata was checked, including lookups that found nothing.
* `list`: a directory's entries were read.
* `write`: the path was created, modified, renamed, or removed, or its metadata changed.
* `exec`: the path was executed as a program, or loaded by the kernel to run one (such as a `#!` interpreter or an ELF loader).
* `xattr`: the path's extended attributes were read or listed.

## Outcomes

Each access kind on a path lists one or more outcomes showing how those system calls ended:

* `ok`: a call succeeded.
* An error name, such as `ENOENT` or `EACCES`: a call failed with that error.
* `errno` followed by a number, such as `errno 200`: a call failed with an unnamed error number.
* `unknown`: the tracer did not see the call finish because the thread was killed during the call.

Outcomes are ordered with `ok` first, then error names in byte order, then `unknown`.

A command's own outcome describes how it finished, or why it did not run:

* `exited`, with the exit code;
* `signaled`, with the signal number that killed it;
* `not_found`, when the program could not be found, with the error;
* `not_executable`, when the program was found but cannot be executed, with the error;
* `start_failed`, when the program was found but failed to start for another reason, with the error;
* `failed`, when kizz or its tracer failed, with the error (this also marks the trace incomplete with a `tracer_failed` reason).

When kizz does not start a process for a command, its single placeholder process has no process ID or exit status,
and its program entry records the name kizz looked up along with every path the lookup checked.

## Completeness

Each executed command reports whether its trace was complete and lists every reason if it was not.
Each reason has one of these kinds (JSON name first, text label second):

* `non_native_system_call`, `non-native system call`: a process made a system call through a non-native ABI
  (32-bit `int 0x80` or x32).
* `untraceable_system_call`, `untraceable system call`:
  a process made a call that can change how paths resolve or use a path in a way the tracer does not record
  (such as `unshare` with `CLONE_NEWNS`).
  The call is counted as soon as it is made, whether or not it succeeds.
* `unknown_system_call`, `unknown system call`: a process made a system call whose number the tracer does not recognize.
  This marks the report incomplete even if a build allows caching such results with `--cache-unknown-syscalls`.
* `tracer_failed`, `tracer failed`: the tracer itself failed, which also sets the command's outcome to `failed`.
* `other`, `other`: any other incompleteness reason reported by the tracer.

Cached commands are not traced, so their completeness is `null` in JSON and `cached, not traced` in text.
The overall report is complete when every executed command was traced completely; cached commands do not affect completeness.
A report never claims to be complete when the tracer reported otherwise.

## Denials

Under `kizz run`, kizz checks the network calls of every traced command and denies any call the step does not allow:
it skips the call, kills the command, and stops the run.
The report is still written, and the offending command records the denial:

* the system call, such as `connect`;
* the socket protocol, whenever kizz could inspect it
  (omitted for non-native calls, when kizz could not read the call's registers, or when it could not inspect the socket);
* the destination address and port, when kizz could read them;
* the peer address and port the socket actually reached, when they differ from the destination;
* the program that made the call (when known) and its process ID;
* in a hierarchical report, the process number in the report;
* any hostnames the command looked up through kizz that resolved to the destination address;
* the denial reason, plus its detail when available.

Each denial reason has one of these kinds (JSON name first, text label second):

* `not_allowed`, `not allowed`: the destination is disallowed—any destination under `network=False`,
  or any destination not matched by a rule for the socket's protocol and destination port under an allow-list.
* `non_native_call`, `non-native call`: the call used a non-native interface
  (`int 0x80` or x32) that kizz does not inspect, with the call as its detail.
* `unread_destination`, `destination not read`: kizz could not read the destination address,
  with what could not be read as its detail.
* `unspecified_family`, `unspecified address family`: a send used the unspecified address family,
  which kizz cannot distinguish from IPv4 or IPv6.
* `uninspectable_socket`, `socket not inspected`: kizz could not inspect the socket to determine its protocol,
  or could not shut down writes on a UDP `connect` socket allowed only as glibc's address probe, with what failed as its detail.
* `peer_mismatch`, `peer not the allowed destination`: after an allowed `connect` returned,
  the socket's peer did not match the destination kizz allowed
  (for example, another thread overwrote the address after the check); the denial records both the destination and the peer.
* `redirect_changed`, `redirected destination changed during the call`:
  kizz rewrote a port-53 call's destination to the command's own DNS endpoint,
  but when the call returned the destination in memory had changed (for example, another thread modified it during the call).

Denials are live data from the run: kizz does not store or replay them, so cached commands never have one.
`kizz execute` does not enforce network policy, so its reports never include denials.

## Names looked up

Kizz intercepts and answers DNS lookups for each traced command.
The report lists every hostname a command queried, deduplicated and sorted by name:

* the hostname as queried;
* how many queries asked for it;
* the IP addresses returned for it, whether answered by kizz's own resolvers or forwarded;
* whether the lookup was answered or refused, and why.

A refused lookup has one of these reasons (JSON name first, text label second):

* `unlisted`, `unlisted`: the hostname is not in the step's allow-list.
* `network_false`, `network=False`: the step runs with `network=False`, which refuses all lookups.
* `not_an_allowed_dns_server`, `not an allowed DNS server`: the command queried a server that is not an allowed DNS server.

Each command records at most 1024 distinct hostnames.
Once that cap is reached, each subsequent lookup for an unrecorded name increments the omitted-lookups counter by 1,
so the omitted count can be higher than the number of distinct omitted hostnames.
IP connections and denials are annotated with any recorded hostnames that resolved to their address.
Lookups are live data from the run: cached commands do not have them, and they never affect a step's cache key or cache check.

## Soft refusals

Some calls from a traced command are soft-refused: kizz skips the call with `ECONNREFUSED` without denying or killing the command,
allowing resolvers to fall back to plain DNS or their next server.
The report lists each soft-refused call once with its target and kind (JSON name first, text label second):

* `resolver_socket`, `resolver socket`: under `kizz execute` only, a `connect` to a local resolver Unix socket
  (`systemd-resolved` or `nscd`) that would otherwise bypass kizz's DNS interception.
  `kizz execute` always refuses these sockets regardless of environment variables; builds refuse them as `unix_socket` instead,
  like any Unix socket not allowed by `sockets`.
* `unix_socket`, `Unix socket not allowed`: a `connect`, or a send with an address, to a Unix socket
  (by path or abstract name)
  that the step's [`sockets`](@/reference/starlark.md#sockets) does not allow and that the command's own process tree did not bind.
  Under a pattern list, kizz matches against the resolved path after expanding `..` components and symbolic links.
  The report shows that path as `resolved` when it differs from the requested path; paths that cannot be resolved
  (such as missing ones) are also refused.
  `kizz execute` allows all Unix sockets except resolver services, so it never reports this kind.
* `encrypted_dns`, `encrypted DNS`: a call to port 853 (DNS over TLS or QUIC), prompting fallback to plain DNS.
* `no_endpoint`, `no DNS endpoint`: a port-53 call when kizz did not have a loopback DNS endpoint available.
* `memory_not_written`, `memory not written`:
  a port-53 call whose destination address could not be safely rewritten in the tracee's memory.

Soft refusals are live data from the run, so cached commands do not have them.
Kizz persists only the sockets from `unix_socket` refusals in the step's cache record
so [`kizz why`](@/reference/command-line.md#kizz-why) can list them; other soft-refusal kinds are never persisted.

## Text

Text output is designed for human reading.
It starts with a header, followed by a block for each command, then the task program (if any), and finally the task's fetches
(if any), separated by blank lines.
Nested lines are indented by two spaces per level.

The header has four lines: the format, version, and mode; whether the trace is complete; the totals;
and the path count for each access kind:

```text
kizz observation report, version 1, hierarchical
trace: complete
totals: commands 1, cached 0, processes 1, programs 1, paths 6, connections 0
paths by access: read 3, probe 2, list 0, write 0, exec 2, xattr 0
```

Each command block starts with `command`, its 1-based index, and its arguments, followed by:

* `program:` and the program's absolute path, or `not found` if lookup failed;
* `directory:` and the working directory;
* `outcome:` and how the command ended (`exited with` and the code, `signaled with` and the signal, or `not found:`,
  `not executable:`, `start failed:`, or `failed:` followed by the error);
* `denied` and the denied call on one line when kizz denied a network call, including the process number in hierarchical reports
  (for example, `denied, process 2: connect to TCP 127.0.0.1:9 by /usr/bin/curl (process 4301): not allowed`).
  The protocol, peer address, and program appear only when known;
  hostnames that resolved to the destination follow its address in parentheses
  (for example, `connect to TCP 140.82.112.3:22 (github.com)`); and any reason detail follows the reason in parentheses;
* `trace:` followed by `complete`, `incomplete`, or `cached, not traced`, with each incompleteness reason on its own indented line
  (showing its kind, its process number in hierarchical reports, and its detail);
* under `kizz run`, when a command ran because inputs changed, `1 input changed:` or `N inputs changed:`,
  followed by one line per changed input in the same format as `kizz why`:
  its access kinds joined with `+` and padded to the widest entry, two spaces, the path in backticks, `:`,
  the change description and `; last written by` with the writer, plus the explanatory line beneath any self-inflicted input;
* for a command that queried DNS, `names looked up:` followed by one line per hostname
  (matching `kizz why`):
  the hostname, `:`, and either its IP addresses, `no address`, or `refused,` with the reason
  (`unlisted`, `network=False`, or `not an allowed DNS server`),
  plus `(N lookups)` when queried more than once (for example, `other.example: refused, unlisted (2 lookups)`).
  If more than 1024 distinct hostnames were queried, a final summary line reports the overflow count;
* for a command with soft-refused calls, `refused softly:` followed by one line per call showing its target and kind
  (for example, `ip TCP 192.0.2.1:853: encrypted DNS`).
  When kizz resolved a Unix socket path to a different path, the resolved path appears in parentheses
  (for example, `unix /tmp/a/link.sock (resolved to /run/docker.sock): Unix socket not allowed`).

Arguments are space-separated and quoted using POSIX shell rules:
any argument that is empty or contains a character other than letters, digits, or `-_./=:,+@%^` is wrapped in single quotes,
with embedded single quotes written as `'\''`.

### Hierarchical text

Hierarchical mode (the default) lists each command's processes beneath its command block,
nested under their parent process in start order:

* `process` and its number, then `pid` and its process ID
  (or `no pid` if unknown),
  `child of process` and its parent's number when it has a parent, and how it ended
  (`exited with` and the code, `signaled with` and the signal, or `end not seen`).
  A process with neither a process ID nor an exit status—such as the placeholder for a command kizz never started—reads `process`,
  its number, and `not started`.
* Under each process, its programs: `program`, its path, `inherited` when the process inherited the program from its parent,
  and its arguments.
* Under each program, its paths grouped by access kind
  (one line for the kind, then each path with its outcomes),
  followed by a `connections:` group listing each connection: `ip`, the protocol when known, and the address
  (such as `ip TCP 127.0.0.1:80` or `ip 127.0.0.1:80`);
  `unix` and the path, plus the resolved path when different
  (such as `unix /tmp/link.sock (resolved to /run/s.sock)`); or `abstract` and the socket name.
  IP connections whose address came from a DNS lookup during the command include the matching hostnames in parentheses
  (such as `ip TCP 140.82.112.3:443 (github.com)`).
  Kizz learns a connection's protocol only when it inspects the socket to enforce policy,
  so `kizz execute` and steps with `network=True` omit the protocol.
  Protocols are live data only: they are never stored in a step's cache record,
  and `kizz why` treats two connections that differ only in protocol as the same connection.
  Empty groups are omitted.

For `kizz run`, the task program follows the commands: `task program:` and the task name, with its paths grouped by access kind.

```sh
PATH=/usr/bin kizz execute --output=report.txt -- wc -w notes.txt
```

```text
kizz observation report, version 1, hierarchical
trace: complete
totals: commands 1, cached 0, processes 1, programs 1, paths 6, connections 0
paths by access: read 3, probe 2, list 0, write 0, exec 2, xattr 0

command 1: wc -w notes.txt
  program: /usr/bin/wc
  directory: /tmp/ref/demo
  outcome: exited with 0
  trace: complete
  process 1, pid 636204, exited with 0
    program /usr/bin/wc: wc -w notes.txt
      read:
        /etc/ld.so.cache: ok
        /lib/x86_64-linux-gnu/libc.so.6: ok
        /tmp/ref/demo/notes.txt: ok
      probe:
        /etc/ld.so.preload: ENOENT
        /usr/bin/wc: ok
      exec:
        /lib64/ld-linux-x86-64.so.2: ok
        /usr/bin/wc: ok
```

When a command's trace is incomplete, each reason appears under its `trace:` line:

```sh
PATH=/usr/bin kizz execute --output=report.txt -- unshare -m true
```

```text
kizz observation report, version 1, hierarchical
trace: incomplete
totals: commands 1, cached 0, processes 1, programs 1, paths 5, connections 0
paths by access: read 2, probe 2, list 0, write 0, exec 2, xattr 0

command 1: unshare -m true
  program: /usr/bin/unshare
  directory: /tmp/ref/demo
  outcome: exited with 1
  trace: incomplete
    untraceable system call, process 1: process 636228 made `unshare` with `CLONE_NEWNS`
  process 1, pid 636228, exited with 1
    program /usr/bin/unshare: unshare -m true
      read:
        /etc/ld.so.cache: ok
        /lib/x86_64-linux-gnu/libc.so.6: ok
      probe:
        /etc/ld.so.preload: ENOENT
        /usr/bin/unshare: ok
      exec:
        /lib64/ld-linux-x86-64.so.2: ok
        /usr/bin/unshare: ok
```

See the [`kizz run` examples](@/reference/command-line.md) for an example of a task program block.

### Compact text

Compact mode omits individual processes: after the command blocks and the task program line,
a final block lists every path across the report once (grouped by access kind), followed by every connection.
Paths accessed by the task program are included in this list.

```sh
PATH=/usr/bin kizz execute --compact --output=report.txt -- wc -w notes.txt
```

```text
kizz observation report, version 1, compact
trace: complete
totals: commands 1, cached 0, processes 1, programs 1, paths 6, connections 0
paths by access: read 3, probe 2, list 0, write 0, exec 2, xattr 0

command 1: wc -w notes.txt
  program: /usr/bin/wc
  directory: /tmp/ref/demo
  outcome: exited with 0
  trace: complete

read:
  /etc/ld.so.cache: ok
  /lib/x86_64-linux-gnu/libc.so.6: ok
  /tmp/ref/demo/notes.txt: ok
probe:
  /etc/ld.so.preload: ENOENT
  /usr/bin/wc: ok
exec:
  /lib64/ld-linux-x86-64.so.2: ok
  /usr/bin/wc: ok
```

Compact mode merges the per-program observations from hierarchical mode, so the set of paths is identical.

### Fetches in text

For `kizz run`, a fetches block follows the task program (identical in hierarchical and compact modes).
Text output omits this block when the task did not perform any fetches, whereas JSON output still includes `"fetches": []`.
The block starts with `fetches:` and the count, followed by each fetch's number, kind, and canonical URL, with `decision:`,
`revision:`, `stale:`, and `files:` underneath.
A fetch reused via `ttl` includes its age, and a fetch reused after a failed check includes the error:

```text
fetches: 2
  fetch 1: file https://example.com/data/schema.json
    decision: fresh, age 120 seconds
    revision: "5f3a" before, "5f3a" now
    stale: no
    files: written 0, removed 0, adopted 0
  fetch 2: tree git+https://example.com/org/docs.git//guide/?ref=main
    decision: changed
    revision: 1b2c... before, 7d8e... now
    stale: no
    files: written 3, removed 1, adopted 0
```

The JSON fields under [`fetches`](#fetches) record the same values.

### Escapes in text

Text output escapes backslashes and control characters in every string—including paths, arguments, error messages, reason details,
task names, and connections—so no value can split across lines:

* backslashes are written `\\`, newlines `\n`, tabs `\t`, and carriage returns `\r`;
* all other control characters (U+0000 through U+001F and U+007F through U+009F) and the line/paragraph separators
  (U+2028 and U+2029)
  are written as `\u{...}` using lowercase hexadecimal without leading zeros (for example, `\u{1b}` for ESC and `\u{0}` for U+0000);
* all other characters are written verbatim.

Because backslashes themselves are escaped, the encoding is unambiguous and never causes two distinct strings to render identically.
Arguments are escaped before shell quoting, so any argument containing an escape sequence is always quoted.
JSON uses standard JSON string escaping instead of these text escapes.

The following command passes an argument containing a tab and a backslash to `sh`, and checks a filename containing the byte `0xFF`:

```sh
PATH=/usr/bin kizz execute --compact --output=report.txt -- \
    sh -c 'test -e "$1" || test -e "$(printf "d\377e")"' sh "$(printf 'a\tb\\c')"
```

```text
kizz observation report, version 1, compact
trace: complete
totals: commands 1, cached 0, processes 2, programs 1, paths 8, connections 0
paths by access: read 2, probe 5, list 0, write 0, exec 2, xattr 0

command 1: sh -c 'test -e "$1" || test -e "$(printf "d\\377e")"' sh 'a\tb\\c'
  program: /usr/bin/sh
  directory: /tmp/ref/demo
  outcome: exited with 1
  trace: complete

read:
  /etc/ld.so.cache: ok
  /lib/x86_64-linux-gnu/libc.so.6: ok
probe:
  /etc/ld.so.preload: ENOENT
  /tmp/ref/demo: ok
  /tmp/ref/demo/a\tb\\c: ENOENT
  /tmp/ref/demo/d�e: EILSEQ
  /usr/bin/sh: ok
exec:
  /lib64/ld-linux-x86-64.so.2: ok
  /usr/bin/sh: ok
```

The path with the tab renders as `a\tb\\c`, and the invalid UTF-8 byte `0xFF` renders as U+FFFD (as described below).
The file system on that machine rejected the invalid filename with `EILSEQ`.

## Strings that are not valid UTF-8

In both text and JSON reports, any invalid UTF-8 byte sequence in a path, argument,
or abstract Unix socket name is replaced by U+FFFD (the replacement character `�`).
As a result, two names that differ only in invalid bytes—or one with invalid bytes
and one containing a literal U+FFFD—render identically.
In the escaping example above, the JSON report records the paths as `"/tmp/ref/demo/a\tb\\c"` and `"/tmp/ref/demo/d�e"`.

## JSON

JSON output is designed for programmatic consumption.
It is formatted as a single JSON object indented by two spaces,
with each field and array element on its own line and a trailing newline.
Fields appear in the order listed below, and empty arrays are written `[]`.
Strings follow standard JSON escaping: `"` and `\` are backslash-escaped; newlines, carriage returns, tabs, backspaces,
and form feeds are written as `\n`, `\r`, `\t`, `\b`, and `\f`;
other characters below U+0020 use `\u00xx` with lowercase hexadecimal digits; and all other characters are written verbatim.

### Versions

`format` is `"kizz-execute"` and `version` is `1`.
New fields may be added without incrementing `version`; changing a field's meaning or removing a field increments `version`.
For example, `denial` and its members, connection `protocol`, DNS `lookups`, and soft `refusals` were all added in version 1.
Consumers should check `format` and `version`, and ignore unknown fields.

### Fields that some objects lack

Every field listed below is always present in the modes that include it (set to `null` when empty), with three exceptions:

* an `outcome` object includes `code`, `signal`, or `error` depending on its `kind`;
* a process's `exit` object includes `code` or `signal` depending on its `kind`;
* a connection object includes `address`, `protocol`, and `hosts` (for `ip`), `path` and optional `resolved` (for `unix`), or `name`
  (for `abstract`) depending on its `kind`.

An observation's `access` object contains only the access kinds observed for that path.
Some fields appear only in hierarchical mode or only in compact mode, as noted in each entry below.

### Hierarchical JSON

```sh
PATH=/usr/bin kizz execute --json --output=report.json -- wc -w notes.txt
```

```json
{
  "format": "kizz-execute",
  "version": 1,
  "mode": "hierarchical",
  "complete": true,
  "totals": {
    "commands": 1,
    "cached": 0,
    "processes": 1,
    "programs": 1,
    "paths": 6,
    "connections": 0,
    "kinds": {
      "read": 3,
      "probe": 2,
      "list": 0,
      "write": 0,
      "exec": 2,
      "xattr": 0
    }
  },
  "commands": [
    {
      "argv": [
        "wc",
        "-w",
        "notes.txt"
      ],
      "program": "/usr/bin/wc",
      "cwd": "/tmp/ref/demo",
      "cached": false,
      "outcome": {
        "kind": "exited",
        "code": 0
      },
      "complete": true,
      "denial": null,
      "incomplete": [],
      "processes": [
        {
          "id": 1,
          "pid": 636214,
          "parent": null,
          "exit": {
            "kind": "exited",
            "code": 0
          },
          "programs": [
            {
              "path": "/usr/bin/wc",
              "args": [
                "wc",
                "-w",
                "notes.txt"
              ],
              "inherited": false,
              "observations": [
                {
                  "path": "/etc/ld.so.cache",
                  "access": {
                    "read": [
                      "ok"
                    ]
                  }
                },
                {
                  "path": "/etc/ld.so.preload",
                  "access": {
                    "probe": [
                      "ENOENT"
                    ]
                  }
                },
                {
                  "path": "/lib/x86_64-linux-gnu/libc.so.6",
                  "access": {
                    "read": [
                      "ok"
                    ]
                  }
                },
                {
                  "path": "/lib64/ld-linux-x86-64.so.2",
                  "access": {
                    "exec": [
                      "ok"
                    ]
                  }
                },
                {
                  "path": "/tmp/ref/demo/notes.txt",
                  "access": {
                    "read": [
                      "ok"
                    ]
                  }
                },
                {
                  "path": "/usr/bin/wc",
                  "access": {
                    "probe": [
                      "ok"
                    ],
                    "exec": [
                      "ok"
                    ]
                  }
                }
              ],
              "connections": []
            }
          ]
        }
      ]
    }
  ],
  "task_program": null,
  "fetches": null
}
```

When a program is not found, the command includes a placeholder process with `pid` and `exit` set to `null`:

```sh
PATH=/usr/bin kizz execute --json --output=report.json -- no-such-tool
```

```json
{
  "format": "kizz-execute",
  "version": 1,
  "mode": "hierarchical",
  "complete": true,
  "totals": {
    "commands": 1,
    "cached": 0,
    "processes": 1,
    "programs": 1,
    "paths": 1,
    "connections": 0,
    "kinds": {
      "read": 0,
      "probe": 1,
      "list": 0,
      "write": 0,
      "exec": 0,
      "xattr": 0
    }
  },
  "commands": [
    {
      "argv": [
        "no-such-tool"
      ],
      "program": null,
      "cwd": "/tmp/ref/demo",
      "cached": false,
      "outcome": {
        "kind": "not_found",
        "error": "program `no-such-tool` was not found in PATH"
      },
      "complete": true,
      "denial": null,
      "incomplete": [],
      "processes": [
        {
          "id": 1,
          "pid": null,
          "parent": null,
          "exit": null,
          "programs": [
            {
              "path": "no-such-tool",
              "args": [
                "no-such-tool"
              ],
              "inherited": false,
              "observations": [
                {
                  "path": "/usr/bin/no-such-tool",
                  "access": {
                    "probe": [
                      "ENOENT"
                    ]
                  }
                }
              ],
              "connections": []
            }
          ]
        }
      ]
    }
  ],
  "task_program": null,
  "fetches": null
}
```

Running `kizz run --json --output=run.json count` after the `count` task's command is cached marks the command as cached
and records the file written by the task program:

```json
{
  "format": "kizz-execute",
  "version": 1,
  "mode": "hierarchical",
  "complete": true,
  "totals": {
    "commands": 1,
    "cached": 1,
    "processes": 0,
    "programs": 0,
    "paths": 1,
    "connections": 0,
    "kinds": {
      "read": 0,
      "probe": 0,
      "list": 0,
      "write": 1,
      "exec": 0,
      "xattr": 0
    }
  },
  "commands": [
    {
      "argv": [
        "wc",
        "-w",
        "notes.txt"
      ],
      "program": "/usr/bin/wc",
      "cwd": "/tmp/ref/demo",
      "cached": true,
      "outcome": {
        "kind": "exited",
        "code": 0
      },
      "complete": null,
      "denial": null,
      "incomplete": [],
      "processes": []
    }
  ],
  "task_program": {
    "task": "kizz.md:5 (Count the words)",
    "observations": [
      {
        "path": "/tmp/ref/demo/out/count.txt",
        "access": {
          "write": [
            "ok"
          ]
        }
      }
    ]
  },
  "fetches": []
}
```

### Compact JSON

Compact mode omits `processes` (and omits `process` from `incomplete` reasons and `denial`).
Instead, it includes top-level `observations` and `connections` arrays, and `task_program` contains only `task`.

```sh
PATH=/usr/bin kizz execute --compact --json --output=report.json -- unshare -m true
```

```json
{
  "format": "kizz-execute",
  "version": 1,
  "mode": "compact",
  "complete": false,
  "totals": {
    "commands": 1,
    "cached": 0,
    "processes": 1,
    "programs": 1,
    "paths": 5,
    "connections": 0,
    "kinds": {
      "read": 2,
      "probe": 2,
      "list": 0,
      "write": 0,
      "exec": 2,
      "xattr": 0
    }
  },
  "commands": [
    {
      "argv": [
        "unshare",
        "-m",
        "true"
      ],
      "program": "/usr/bin/unshare",
      "cwd": "/tmp/ref/demo",
      "cached": false,
      "outcome": {
        "kind": "exited",
        "code": 1
      },
      "complete": false,
      "denial": null,
      "incomplete": [
        {
          "kind": "untraceable_system_call",
          "detail": "process 636233 made `unshare` with `CLONE_NEWNS`",
          "number": null
        }
      ]
    }
  ],
  "task_program": null,
  "fetches": null,
  "observations": [
    {
      "path": "/etc/ld.so.cache",
      "access": {
        "read": [
          "ok"
        ]
      }
    },
    {
      "path": "/etc/ld.so.preload",
      "access": {
        "probe": [
          "ENOENT"
        ]
      }
    },
    {
      "path": "/lib/x86_64-linux-gnu/libc.so.6",
      "access": {
        "read": [
          "ok"
        ]
      }
    },
    {
      "path": "/lib64/ld-linux-x86-64.so.2",
      "access": {
        "exec": [
          "ok"
        ]
      }
    },
    {
      "path": "/usr/bin/unshare",
      "access": {
        "probe": [
          "ok"
        ],
        "exec": [
          "ok"
        ]
      }
    }
  ],
  "connections": []
}
```

## JSON fields

Each field is named by its path from the top-level object, using `.` for object members and `[]` for array elements.
"Both modes" means the field appears in both hierarchical and compact reports.

### `format`

String (`"kizz-execute"`): format name.
Both modes.

### `version`

Number (`1`): format version.
See [Versions](#versions) for compatibility rules.
Both modes.

### `mode`

String (`"hierarchical"` or `"compact"`): report mode, selected by `--compact`.
Both modes.

### `complete`

Boolean: `true` if every executed command was traced completely; `false` otherwise.
Cached commands do not affect this flag, so a report with only cached commands is complete.
Both modes.

### `totals`

Object containing aggregate counts for the report.
Both modes.

### `totals.commands`

Number: total commands in the report, including cached ones.
Both modes.

### `totals.cached`

Number: commands served from the cache.
Both modes.

### `totals.processes`

Number: total processes across all commands, including placeholder processes.
Cached commands do not have processes.
Both modes.

### `totals.programs`

Number: total non-inherited program entries across all processes.
Both modes.

### `totals.paths`

Number: distinct paths across the entire report, including the task program's accesses.
Both modes.

### `totals.connections`

Number: distinct connections across the entire report.
Both modes.

### `totals.kinds`

Object with one count per access kind, in the order `read`, `probe`, `list`, `write`, `exec`, `xattr`.
Each field counts distinct paths that had that access kind, so a single path can be counted under multiple kinds.
Both modes.

### `totals.kinds.read`

Number: distinct paths whose content was read.
Both modes.

### `totals.kinds.probe`

Number: distinct paths whose existence or metadata was checked.
Both modes.

### `totals.kinds.list`

Number: distinct directories whose entries were read.
Both modes.

### `totals.kinds.write`

Number: distinct paths that were written.
Both modes.

### `totals.kinds.exec`

Number: distinct paths executed as programs or loaded to run a program.
Both modes.

### `totals.kinds.xattr`

Number: distinct paths whose extended attributes were read or listed.
Both modes.

### `commands`

Array of commands in execution order.
`kizz execute` includes one command; `kizz run` includes one for each step reached during the run.
Both modes.

### `commands[].argv`

Array of strings: command arguments, starting with the program name as invoked (for example, `wc`).
Both modes.

### `commands[].program`

String or `null`: absolute path of the resolved program, or `null` if lookup failed.
Both modes.

### `commands[].cwd`

String: command's working directory as an absolute path.
Both modes.

### `commands[].cached`

Boolean: `true` if the command result came from the cache (and was not traced).
Both modes.

### `commands[].outcome`

Object describing how the command ended, or why it did not run.
Both modes.

### `commands[].outcome.kind`

String: `exited`, `signaled`, `not_found`, `not_executable`, `start_failed`, or `failed`.
See [Outcomes](#outcomes).
Both modes.

### `commands[].outcome.code`

Number: exit code.
Present only when `kind` is `exited`.
Both modes.

### `commands[].outcome.signal`

Number: signal number that killed the command.
Present only when `kind` is `signaled`.
Both modes.

### `commands[].outcome.error`

String: error message.
Present only when `kind` is `not_found`, `not_executable`, `start_failed`, or `failed`.
Both modes.

### `commands[].complete`

Boolean or `null`: `true` if the command was traced completely, `false` if incomplete, or `null` if cached.
Both modes.

### `commands[].denial`

Object or `null`: the network call kizz denied (see [Denials](#denials)), or `null` if no call was denied
(always `null` for cached commands and under `kizz execute`).
When non-null, all members below are present, with `null` for unknown values.
Both modes.

### `commands[].denial.system_call`

String: name of the denied system call (for example, `connect` or `sendto`).
Both modes.

### `commands[].denial.protocol`

String or `null`: socket protocol (`tcp`, `udp`, or `protocol <N>` such as `protocol 132`), or `null` if kizz could not determine it
(for example, a non-native call, unreadable registers, or an uninspectable socket).
Both modes.

### `commands[].denial.address`

String or `null`: destination IP address (for example, `127.0.0.1` or `::1`), or `null` if kizz could not read it.
Both modes.

### `commands[].denial.port`

Number or `null`: destination port, or `null` if kizz could not read the destination.
Both modes.

### `commands[].denial.hosts`

Array of strings: hostnames the command looked up through kizz that resolved to the destination address, deduplicated and sorted.
Empty if no recorded lookup matched or if kizz could not read the destination.
Both modes.

### `commands[].denial.peer_address`

String or `null`: IP address the socket actually reached when it differed from the destination, or `null` otherwise.
Both modes.

### `commands[].denial.peer_port`

Number or `null`: port the socket actually reached when it differed from the destination, or `null` otherwise.
Both modes.

### `commands[].denial.program`

String or `null`: absolute path of the program that made the call, or `null` if unknown.
Both modes.

### `commands[].denial.pid`

Number: process ID of the process that made the call.
Both modes.

### `commands[].denial.process`

Number: process number matching `commands[].processes[].id`.
Hierarchical reports only.

### `commands[].denial.reason`

String: `not_allowed`, `non_native_call`, `unread_destination`, `unspecified_family`, `uninspectable_socket`, `peer_mismatch`,
or `redirect_changed`.
See [Denials](#denials).
Both modes.

### `commands[].denial.detail`

String or `null`: detail for `non_native_call`, `unread_destination`, and `uninspectable_socket`; `null` for other reasons.
Both modes.

### `commands[].incomplete`

Array of reasons the command's trace was incomplete, deduplicated and sorted.
Empty for completely traced commands and cached commands.
Both modes.

### `commands[].incomplete[].kind`

String: `non_native_system_call`, `untraceable_system_call`, `unknown_system_call`, `tracer_failed`, or `other`.
See [Completeness](#completeness).
Both modes.

### `commands[].incomplete[].detail`

String: human-readable description of the reason (such as the process and system call).
Both modes.

### `commands[].incomplete[].number`

Number or `null`: system call number for `unknown_system_call`; `null` for all other kinds.
Both modes.

### `commands[].incomplete[].process`

Number or `null`: process number (`commands[].processes[].id`) whose program triggered the reason, or `null` if unknown.
Hierarchical reports only.

### `commands[].changed_inputs`

Array of changed inputs that triggered the command under `kizz run`, in reason order.
Empty for cached commands, commands that ran without a changed input (such as a new command), and always empty under `kizz execute`
(which does not use a cache).
Each element uses the same data model as `kizz why` explanations.
Both modes.

### `commands[].changed_inputs[].path`

String: absolute path of the input.
Both modes.

### `commands[].changed_inputs[].kind`

String: primary access kind (the first element of `kinds`): `read`, `exec`, `list`, `xattr`, `probe`, `missing`, `write`,
or `unknown`.
`missing` means the command probed a path that did not exist and now does; `unknown` means the access kinds are not known.
Both modes.

### `commands[].changed_inputs[].kinds`

Array of strings: all access kinds for the input, in the order `read`, `exec`, `list`, `xattr`, `probe`, `missing`, `write`,
`unknown`.
`missing` and `unknown` always appear alone.
`write` appears only for a self-inflicted input or a path that was only written.
Both modes.

### `commands[].changed_inputs[].change`

String: kind of change (`content`, `metadata`, `size`, `permissions`, `owner`, `timestamps`, `type`, `appeared`, `disappeared`,
`entries`, `order`, `attributes`, or `link_target`).
Both modes.

### `commands[].changed_inputs[].detail`

String: description of the change as printed in an explanation, without the writer suffix
(for example, `metadata only, not read, so not hashed: inode 1234 → 5678`).
Both modes.

### `commands[].changed_inputs[].fields`

Array of differing metadata fields, each with its old and new values.
Empty when the change does not report individual fields (such as `content`, `appeared`, `entries`, or `order`).
Both modes.

### `commands[].changed_inputs[].fields[].name`

String: field name (`size`, `modified`, `changed`, `inode`, `device`, `mode`, `owner`, `type`, or `target`).
Both modes.

### `commands[].changed_inputs[].fields[].old`

String: previously recorded value, formatted as in explanations
(timestamps as seconds since the Unix epoch with nine decimal places, `mode` as four octal digits, `owner` as `uid:gid`).
Both modes.

### `commands[].changed_inputs[].fields[].new`

String: current value, formatted the same way as `old`.
Both modes.

### `commands[].changed_inputs[].added`

Array of strings: directory entries or extended attributes that appeared, sorted by name.
Empty for any other kind of change.
Both modes.

### `commands[].changed_inputs[].removed`

Array of strings: directory entries or extended attributes that disappeared, sorted by name (same format as `added`).
Both modes.

### `commands[].changed_inputs[].retyped`

Array of strings: directory entries whose file type changed, or extended attributes whose value changed, sorted by name
(same format as `added`).
Both modes.

### `commands[].changed_inputs[].writer`

String: who last wrote the input—the text following `last written by` in an explanation (for example, `something outside kizz`).
Both modes.

### `commands[].changed_inputs[].self_inflicted`

Boolean: `true` if the change is self-inflicted
(the command both writes and reads the input, or another step writes it on every build); `false` otherwise.
Both modes.

### `commands[].lookups`

Array of hostnames the command looked up through kizz (see [Names looked up](#names-looked-up)), deduplicated and sorted by name.
Holds at most 1024 entries; `lookups_omitted` counts lookups beyond that cap.
Empty if the command did not make any DNS queries, came from the cache, or did not have its DNS intercepted.
Both modes.

### `commands[].lookups[].name`

String: hostname as queried.
Both modes.

### `commands[].lookups[].count`

Number: total queries made for this hostname.
Both modes.

### `commands[].lookups[].addresses`

Array of strings: IP addresses returned for the hostname
(for example, `140.82.112.3`), deduplicated and sorted, whether answered by kizz's own resolvers or forwarded.
Empty for refused lookups or names with no address.
Both modes.

### `commands[].lookups[].result`

String: `answered` if at least one query for the name was answered or forwarded; `refused` if every query was refused.
Both modes.

### `commands[].lookups[].reason`

String or `null`: refusal reason when `result` is `refused`
(`unlisted`, `network_false`, or `not_an_allowed_dns_server`; see [Names looked up](#names-looked-up)),
or `null` when `result` is `answered`.
Both modes.

### `commands[].lookups_omitted`

Number: count of DNS lookups for unrecorded hostnames after reaching the 1024-name cap (0 if under the cap).
Because names past the cap are not tracked, every lookup for them is counted,
so this number can exceed the number of distinct omitted names.
Both modes.

### `commands[].refusals`

Array of soft-refused calls made by the command
(see [Soft refusals](#soft-refusals)), deduplicated and sorted by kind, then by target.
Empty for cached commands.
Both modes.

### `commands[].refusals[].kind`

String: `resolver_socket`, `unix_socket`, `encrypted_dns`, `no_endpoint`, or `memory_not_written`.
See [Soft refusals](#soft-refusals).
Both modes.

### `commands[].refusals[].target`

String: call target—an IP address and port
(such as `192.0.2.1:853` or `[::1]:53`), a Unix socket path as given by the command, or an abstract Unix socket name.
Both modes.

### `commands[].refusals[].resolved`

String: resolved path after expanding `..` components and symbolic links,
present only for path-based Unix sockets that resolved to a different path.
This is the path matched against the step's [`sockets`](@/reference/starlark.md#sockets) patterns.
Both modes.

### `commands[].processes`

Array of the command's processes in start order.
Empty for cached commands; a command that did not start a process has one placeholder process.
Hierarchical reports only.

### `commands[].processes[].id`

Number: sequential process ID starting at 1, unique across all commands in the report.
The first process of each command is the command itself.
Hierarchical reports only.

### `commands[].processes[].pid`

Number or `null`: OS process ID, or `null` if no process was started or the PID is unknown.
Hierarchical reports only.

### `commands[].processes[].parent`

Number or `null`: `id` of the parent process within the command's tree, or `null` if it has no parent in the tree
(such as the command's first process).
Hierarchical reports only.

### `commands[].processes[].exit`

Object or `null`: how the process ended, or `null` if the tracer did not observe it exit.
Hierarchical reports only.

### `commands[].processes[].exit.kind`

String: `exited` or `signaled`.
Hierarchical reports only.

### `commands[].processes[].exit.code`

Number: process exit code.
Present only when `kind` is `exited`.
Hierarchical reports only.

### `commands[].processes[].exit.signal`

Number: signal number that killed the process.
Present only when `kind` is `signaled`.
Hierarchical reports only.

### `commands[].processes[].programs`

Array of programs executed by the process, in execution order.
A process created by `fork`, `vfork`, or `clone` initially runs its parent's program,
which is listed with `inherited: true` only if observations or connections are attributed to it;
each successful `exec` appends the new program.
Hierarchical reports only.

### `commands[].processes[].programs[].path`

String: resolved program path from `exec`, or the looked-up command name for a placeholder process.
Hierarchical reports only.

### `commands[].processes[].programs[].args`

Array of strings: arguments passed to the program, starting with `argv[0]`.
Hierarchical reports only.

### `commands[].processes[].programs[].inherited`

Boolean: `true` if the process inherited this program from its parent rather than executing it directly.
Hierarchical reports only.

### `commands[].processes[].programs[].observations`

Array of paths accessed by the program, deduplicated and sorted by path.
A successful `exec` is attributed to the newly executed program; a failed `exec` is attributed to the calling program.
Paths checked by kizz when looking up the command's executable are attributed to the first program of the first process.
Hierarchical reports only.

### `commands[].processes[].programs[].observations[].path`

String: absolute path.
Hierarchical reports only.

### `commands[].processes[].programs[].observations[].access`

Object mapping each observed access kind on this path to its array of outcomes.
Hierarchical reports only.

### `commands[].processes[].programs[].observations[].access.read`

Array of outcome strings (such as `["ok"]`), present when the path's content was read.
Hierarchical reports only.

### `commands[].processes[].programs[].observations[].access.probe`

Array of outcome strings, present when the path's existence or metadata was checked.
Hierarchical reports only.

### `commands[].processes[].programs[].observations[].access.list`

Array of outcome strings, present when the directory's entries were read.
Hierarchical reports only.

### `commands[].processes[].programs[].observations[].access.write`

Array of outcome strings, present when the path was written.
Hierarchical reports only.

### `commands[].processes[].programs[].observations[].access.exec`

Array of outcome strings, present when the path was executed or loaded to run a program.
Hierarchical reports only.

### `commands[].processes[].programs[].observations[].access.xattr`

Array of outcome strings, present when the path's extended attributes were read or listed.
Hierarchical reports only.

### `commands[].processes[].programs[].connections`

Array of network and Unix socket connections made by the program, deduplicated and sorted.
An IP connection appears once per observed protocol, and once more with `protocol: null` if kizz did not learn the protocol.
Kizz does not observe data received over connections.
Hierarchical reports only.

### `commands[].processes[].programs[].connections[].kind`

String: `ip` (IPv4/IPv6 address and port), `unix` (path-based Unix socket), or `abstract` (abstract-namespace Unix socket).
Hierarchical reports only.

### `commands[].processes[].programs[].connections[].address`

String: IP address and port (such as `127.0.0.1:80` or `[::1]:443`).
Present only when `kind` is `ip`.
Hierarchical reports only.

### `commands[].processes[].programs[].connections[].protocol`

String or `null`: socket protocol (`tcp`, `udp`, or `protocol <N>` such as `protocol 132`, matching `commands[].denial.protocol`),
or `null` if unknown.
Kizz learns the protocol only when it inspects the socket to enforce policy,
so it is `null` under `kizz execute` and for steps with `network=True`.
Protocols are live data and are never persisted.
Present only when `kind` is `ip`.
Hierarchical reports only.

### `commands[].processes[].programs[].connections[].hosts`

Array of strings: hostnames the command looked up through kizz that resolved to this address, deduplicated and sorted.
Empty if no recorded lookup matched (for example, when connecting directly to an IP address).
Names beyond the `commands[].lookups` cap are not tracked and do not appear here.
Present only when `kind` is `ip`.
Hierarchical reports only.

### `commands[].processes[].programs[].connections[].path`

String: absolute Unix socket path as given by the command.
Present only when `kind` is `unix`.
Hierarchical reports only.

### `commands[].processes[].programs[].connections[].resolved`

String: resolved path after expanding `..` components and symbolic links within the command's root.
Present only when `kind` is `unix` and the resolved path differs from `path`.
Kizz resolves socket paths only when matching against a step's [`sockets`](@/reference/starlark.md#sockets) pattern list,
so this field appears only under a pattern list.
Hierarchical reports only.

### `commands[].processes[].programs[].connections[].name`

String: abstract Unix socket name without its leading null byte.
Present only when `kind` is `abstract`.
Hierarchical reports only.

### `task_program`

Object recording the task program's own file accesses for `kizz run`, or `null` for `kizz execute`.
This covers accesses made directly by the Starlark program (such as `fs.write`), not by commands it runs.
Both modes.

### `task_program.task`

String: task label as shown in kizz output (for example, `kizz.md:5 (Count the words)`).
Both modes.

### `task_program.observations`

Array of paths accessed by the task program, deduplicated and sorted by path.
In compact mode, these paths are merged into the top-level `observations` array.
Hierarchical reports only.

### `task_program.observations[].path`

String: absolute path.
Hierarchical reports only.

### `task_program.observations[].access`

Object mapping each observed access kind on this path to its array of outcomes.
Hierarchical reports only.

### `task_program.observations[].access.read`

Array of outcome strings, present when the task program read the path's content.
Hierarchical reports only.

### `task_program.observations[].access.probe`

Array of outcome strings, present when the task program checked the path's existence or metadata.
Hierarchical reports only.

### `task_program.observations[].access.list`

Array of outcome strings, present when the task program read the directory's entries.
Hierarchical reports only.

### `task_program.observations[].access.write`

Array of outcome strings, present when the task program wrote the path.
Hierarchical reports only.

### `task_program.observations[].access.exec`

Array of outcome strings for executing a path.
Task programs only read, probe, list, and write paths, so this field never appears.
Hierarchical reports only.

### `task_program.observations[].access.xattr`

Array of outcome strings for extended attributes.
Task programs only read, probe, list, and write paths, so this field never appears.
Hierarchical reports only.

### `fetches`

Array of fetches performed by the task for `kizz run`, or `null` for `kizz execute` (identical in both modes).
Lists every `fetch()` call and remote `load()` in execution order,
as described in [Seeing what was fetched](@/guide/fetching.md#seeing-what-was-fetched).
Passwords, headers, and header values are never included.
Both modes.

### `fetches[].url`

String: canonical source URL.
Never includes a password, and includes a username only for `git+ssh`.
Both modes.

### `fetches[].kind`

String: `file` (single-file `fetch()`), `tree` (mirrored directory `fetch()`), or `module` (remote Starlark module).
Both modes.

### `fetches[].decision`

String describing how kizz resolved the fetch (both modes):

* `changed`: checked upstream and content changed (or nothing was cached).
* `unchanged`: checked upstream and content matched the cache.
* `fresh`: skipped upstream check because the last successful check is still within `ttl` (`age` gives its age in seconds).
* `reused`: reused an upstream check already performed earlier in the same build.
* `at_commit`: loaded a relative module at the parent remote module's cached commit without contacting upstream.
* `immutable`: source is immutable and already cached, so upstream is never checked.
* `offline`: running offline, so the cached copy or on-disk files were used without checking upstream.
* `reused_after_failure`: upstream check failed without a response and `on_failure` fell back to the cached copy
  (`error` gives the error message).

### `fetches[].old_revision`

String or `null`: previously cached revision (such as a commit ID or `ETag`), or `null`.
Both modes.

### `fetches[].new_revision`

String or `null`: revision used by this fetch, or `null` if upstream did not provide one.
Both modes.

### `fetches[].age`

Number or `null`: seconds since the last successful check when `decision` is `fresh`; `null` otherwise.
Both modes.

### `fetches[].error`

String or `null`: error message from the failed check when `decision` is `reused_after_failure`; `null` otherwise.
Both modes.

### `fetches[].stale`

Boolean: `true` if the copy used was not verified against upstream (after a failed check or offline).
Both modes.

### `fetches[].written`

Number: files created or updated by the fetch.
Both modes.

### `fetches[].removed`

Number: files removed from the mirror by the fetch.
Both modes.

### `fetches[].adopted`

Number: existing files on disk that already matched upstream content without a prior fetch record,
and were adopted into the record without rewriting.
Both modes.

### `observations`

Array of every distinct path across the report
(including task program accesses), sorted by path, with all access kinds and outcomes observed anywhere in the report.
Compact reports only.

### `observations[].path`

String: absolute path.
Compact reports only.

### `observations[].access`

Object mapping each observed access kind on this path to its array of outcomes.
Compact reports only.

### `observations[].access.read`

Array of outcome strings, present when the path's content was read.
Compact reports only.

### `observations[].access.probe`

Array of outcome strings, present when the path's existence or metadata was checked.
Compact reports only.

### `observations[].access.list`

Array of outcome strings, present when the directory's entries were read.
Compact reports only.

### `observations[].access.write`

Array of outcome strings, present when the path was written.
Compact reports only.

### `observations[].access.exec`

Array of outcome strings, present when the path was executed or loaded to run a program.
Compact reports only.

### `observations[].access.xattr`

Array of outcome strings, present when the path's extended attributes were read or listed.
Compact reports only.

### `connections`

Array of every distinct connection across the report, sorted.
Compact reports only.

### `connections[].kind`

String: `ip`, `unix`, or `abstract` (same as program connections).
Compact reports only.

### `connections[].address`

String: IP address and port.
Present only when `kind` is `ip`.
Compact reports only.

### `connections[].protocol`

String or `null`: socket protocol, or `null` if unknown (same as program connections).
Present only when `kind` is `ip`.
Compact reports only.

### `connections[].hosts`

Array of strings: hostnames looked up by the command that made this connection and resolving to its address, deduplicated and sorted
(same as program connections).
Present only when `kind` is `ip`.
Compact reports only.

### `connections[].path`

String: absolute Unix socket path as given by the command.
Present only when `kind` is `unix`.
Compact reports only.

### `connections[].resolved`

String: resolved path after expanding `..` components and symbolic links,
present only when `kind` is `unix` and the resolved path differs from `path` (same as program connections).
Compact reports only.

### `connections[].name`

String: abstract Unix socket name without its leading null byte.
Present only when `kind` is `abstract`.
Compact reports only.
