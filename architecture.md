# Kizz architecture and version 1 plan

License: AGPL-3.0-only, except the Starlark standard library under `stdlib/`, which is Apache-2.0.
Status: working plan for the first version, revised on 2026-10-23 from the original outline,
amended on 2026-11-25 with [network assets](#network-assets),
on 2026-12-13 with the [network policy of commands](#network-policy-of-commands),
and on 2026-12-14 with [cache clones](#cache-clones).

This plan turns the original outline into a design for the first version of kizz.
It records every decision made so far and fills in the remaining design.
Anything marked *Proposed* has not been decided yet;
[Open questions](#open-questions) lists each of those items with the phase that needs the answer.

## Glossary

* `kizz.md`: a Markdown file named exactly `kizz.md`.
  These are the only files kizz reads to find work.
* Target: a name given on the command line, such as `ci` or `check`.
* Task: a Starlark code block in a `kizz.md`, tagged with one or more targets, a name, or both.
  Each task is a small program.
* Task option: a `key=value` word in a task block's info string, such as `name=lint` or `cache=never`.
* Step: one command that a task runs with `run()`.
  Steps are what kizz traces and caches.
* Observation: one path a step touched, how it touched it, and the path's state when the step finished.
* Caller environment: the environment kizz itself was started with.
* Task environment: the environment a task builds explicitly and passes to the commands it runs.
* Source: a file, or a tree of files, that kizz itself reads over the network, named by a URL.
  Remote modules and `fetch()` read sources.
* Canonical URL: a source's URL without its fragment, normalized; it identifies the source in the cache.
* Fetch store: the part of the cache that holds what kizz fetched: source records, destination records and content files.
* Mirror: a directory that a `fetch()` of a tree keeps equal to the upstream tree, after its filter.
* Destination record: the cache's record of a mirror that is not vendored: its source, the files it wrote with their hashes,
  and the directories it created.
* Vendored tree: a mirror that the project commits,
  whose record is the `.kizz.vendor` file in its root instead of a destination record.
* Canonical database: the database in `<cache>/db/`, which holds what every run has merged.
* Clone: a private copy of the canonical database in `<cache>/clones/<uuid>/`,
  which one `kizz build` or `kizz run` builds against and merges back when it ends; see [Cache clones](#cache-clones).
* Journal: the keys that a clone wrote or deleted, which the clone records in its own database with each commit.
* Stamp: a UUIDv7 that every stored value outside `meta/` carries, of when it was written;
  the merge keeps the value with the newest stamp.

## Decision record

These decisions came out of the review of the original outline.

| Topic | Decision |
| --- | --- |
| Name | `kizz` everywhere: the binary, `kizz.md` files, the cache directory, and `KIZZ_CACHE_DIR`. |
| First version | The core builder, with `kizz execute` to observe any command and `kizz run` to run one task. Container image building comes later, as an extension of the core. |
| Platforms | Linux only. The one concession is a clean module boundary, so the core logic does not depend on how commands are run or traced. |
| Build daemons | Not supported. Their work cannot be traced; builds that need them should use another tool. |
| Unknown inputs | A step with no record has never run, so it runs. |
| Task programs | Tasks are small Starlark programs. Kizz does not run plain lists of commands. |
| Exit codes | A task program decides whether an exit code fails its task and under which conditions. A non-zero code never fails anything by itself; sometimes a negative result is the one you want, and sometimes the code does not matter. A non-zero code that the task program neither expects nor checks gets a loud warning, and `kizz build --fail-unchecked` makes it fail the task. |
| Captured output | Output can be captured as separate standard output and standard error, or interleaved. Output that is captured and then passed to another step (not piped) becomes a dependency of that step. |
| Cached results | The exit status and captured output of each step are cached and replayed to the task program on a hit. |
| Environment | Each task starts with an empty environment. Task programs read the caller environment and named `.env` files with defaults, inject variables into the environment of later commands, and clear it. The environment is a tracked input, and tasks are explicit about every variable their commands see. |
| Shared code | Task programs call functions, so common build sequences are shared and parameterized. |
| Files and data | Task programs read and write files, including structured JSON reads and writes, and those accesses are tracked. |
| Cache location | One common cache in the user's standard cache directory (`~/.cache/kizz`), stored in a key-value database. An environment variable overrides the location. |
| Cache scope | Builds started anywhere share the cache. Building deep in a tree and then several directories higher reuses the results already built below. The cache belongs to one machine and user: it is not portable between builders. |
| Database | SurrealKV. |
| Record encoding | CBOR, which suits binary data such as hashes and captured output, encoded with the `minicbor` library. |
| Lock file | Two builds never hold the cache lock together: the first wins and the other waits. The waiting build is told who and what it is waiting for. The lock cleans itself up when a build stops, even if the build does not stop cleanly. Since [cache clones](#cache-clones) a build or a run holds it only to clone the database and to merge back, so builds no longer wait for each other's whole run. |
| No git | No git for discovery or build identity, and no idea of a repository there. A build starts in the current directory and collects every `kizz.md` below it. Git is one fetch transport, needed only by builds that use `git+` URLs. |
| Ignored `kizz.md` | Discovery uses every `kizz.md`, including ones git ignores. The helper warning for those files is deferred; see the answers below. |
| Other Markdown | Only `kizz.md` files are read. Every other Markdown file is documentation. |
| Dependency management | No dependency resolution. Remote modules and fetched files are explicit network inputs that a task program declares by URL, and kizz fetches exactly what is named, without resolving versions or transitive dependencies. The other inputs users manage are environment variables, which cannot be handled automatically. |
| Task program in the key | The task's Starlark source is part of every step key, because it decides which commands run and in what order. Editing it re-runs the task's commands. |
| No sandbox | Task programs do I/O and run any command. Paths such as `../../../../common-file.txt` are allowed and are never treated as security violations. Users who want isolation run kizz in a container. The one restriction, decided on 2026-12-13, is the [network policy of commands](#network-policy-of-commands): the IPv4 and IPv6 network access of a traced command is denied unless its `network` argument allows it. |
| Missing files | A lookup that finds nothing (`ENOENT`) is a dependency, both so builds stay correct and so unexpected configuration-file lookups are visible. |
| Directory listings | Directory listings are dependencies, including the order in which the file system returns the entries. |
| Explanations | Kizz says exactly why it ran each command and which things changed. |
| Hermeticity | Not a goal. The goal is fast, cacheable, reliable builds without hand-written dependency lists, which nobody can maintain accurately. |
| Untrackable behavior | Assumed absent. A user who knows a command breaks that assumption marks it to run on every build. Its dependencies are still tracked, and if it changes nothing other steps depend on, the cost is time, not a broken cache. A system call that the tracer does not know makes the result not cached unless `kizz build --cache-unknown-syscalls` is given, and kizz warns about it either way. Connections to the network and to Unix sockets are recorded. Since the decision of 2026-12-13, the IPv4 and IPv6 network access of a traced command is governed by its `network` argument, as [Network policy of commands](#network-policy-of-commands) says: by default it is denied, the build stops and the denial is reported; `network = True` allows any traffic and only records it, except DNS, port 853 and the resolver sockets, which since 2026-12-16 are intercepted or refused softly in every mode; a list allows only the listed destinations. Kizz warns about Unix socket connections unless the step sets `network = True`, and that result is still cached. Since the decision of 2026-12-18, Unix sockets have a policy of their own, the `sockets` argument of `run()`, and `network` covers IPv4 and IPv6 only: a Unix socket that `sockets` does not allow is refused softly, an allowed one is recorded, there is no Unix socket warning any more, and the resolver sockets are no longer refused by a special case in builds, only by `kizz execute`. Machine and process state is recorded with each step and counts as an input only for a step that names it. Network access that kizz performs and validates itself, for remote modules and `fetch()`, is the exception: kizz checks those sources upstream, and stores and hashes what it gets. |
| Tool awareness | None. Tool caches are tracked at file level like any other files. A tool that makes itself uncacheable is uncacheable, and kizz reports exactly why, for example that something else changed a file while the command ran, or that the build changes a command's input on every build. Users may ignore a file, glob, or regular expression, or a set of them. Users drive exceptions, not dependencies. Kizz adds exactly one exception of its own: the run directory's `.kizz.json`, which is [never a dependency](#never-a-dependency) and is not configurable. |
| Inputs | Anything read during the build is an input. To exclude a file, stop the tool from reading it, or add an exception. Kizz itself stays oblivious. |
| Change detection | Different size: changed. Same size and same metadata: unchanged. Same size but different metadata: maybe changed, so compare hashes. A different type, permission bits or owner is always a change, whatever the content. A command run with `timestamps = True` also counts a different timestamp as a change. |
| Hashing | Only files that are read are hashed. For any other file, such as one that was only checked, kizz records that it was touched and its metadata only. |
| `/proc` and `/sys` | Reads are recorded, so it is known they happened, but they do not invalidate the cache. A command option lists specific `/proc` or `/sys` files whose reads do invalidate, so the user decides whether they are meaningful. |
| Concurrency | Concurrent caches, and ripgrep-style concurrent scanning wherever possible to find files, dependencies and so on. |
| Execution order | Sequential until everything works. `kizz build` has an option for it: `--sequential` is the default, and `--parallel` is an error until parallel execution is implemented. |
| Language | Rust, not Go. |
| Command line and output | The same libraries as the cbork CLI. One command, `kizz`, with subcommands; possible future subcommands are stubbed. |
| Quality gates | Clippy and the other Rust lints copied from cbork, plus Markdown linting and spell checking. |
| Build tooling | Cargo bootstraps kizz. The tasks in `kizz.md` define its self-hosted build. `kizz build fix+ci` is the quality gate. |
| Spelling dictionary | Subagents only append words to the dictionary. The CI recipe sorts it and removes duplicates, so appends from several agents never conflict. |

The open questions of earlier drafts were answered as follows:

| Topic | Decision |
| --- | --- |
| Build without a target | `kizz build` with no target is an error that lists the available targets. |
| Exit status | 0 on success, 1 when a task fails, 2 for usage or configuration errors, and 130 when interrupted. |
| `Cargo.lock` | Committed, unlike in cbork, because kizz is a binary. |
| Untagged blocks | A `starlark` block with neither targets nor a name in a `kizz.md` gets a warning, not an error. |
| Symbolic links | Discovery follows symbolic links to directories. A link that would make it recurse is skipped with a warning, and a `kizz.md` reached through several paths runs once, under the first path in sorted order. |
| Git ignore rules | Not consulted for now. Discovery finds every `kizz.md` and uses it. |
| Target names | Letters, digits, `_`, `.` and `-`; task names use the same characters. |
| Dotenv files | No `${VAR}` expansion. The URL fragment of a remote `load()` differs: its options are runtime options of the caller, like a command-line flag, and never change a cache identity. |
| Writes from task programs | Only when the content differs. |
| Output decoding | Task programs get output with invalid UTF-8 replaced; the cache keeps the raw bytes. |
| Recent modification times | A recorded modification time within two seconds of when the record was written forces hashing. |
| `track` | The option that makes `/proc` and `/sys` files count is named `track`. |
| Directory entry names | Kept for listed directories with up to 1,000 entries, for explanations. |
| Environment values | Explanations name changed variables; values appear only with `--verbose`. |
| Self-inflicted re-runs | A step that re-runs in consecutive builds for the same self-inflicted reason gets a loud warning. A command that rewrites a file it read no longer makes itself uncacheable, so the warning arises for an input that the build itself changes every time, such as one written by a step that runs in every build. |
| Self-written inputs | Self-modification is not a problem: a command may read a file and write it. If the file's content (its hash) changed, kizz records the new state and the step runs again in another pass; if the bytes are the same, nothing changed and no pass follows. Content decides, never an open for writing or a touched timestamp. A file that something other than the command changed while it ran is a race, and the result stays uncacheable. |
| Default order | Parent directories before subdirectories; the learned order overrides it. |
| Pass limit | A build stops when no task is unsettled, and fails early when two consecutive passes leave the same tasks unsettled. `kizz build --max-passes=N`, N at least 1, bounds the passes; the default is 10 when the order of the selected tasks is learned, and otherwise the larger of 10 and one more than the number of selected tasks. The failure says which rule stopped the build and names the tasks and paths. |
| Failures | No fail-fast, and no `--keep-going`: a build tries every task. The one exception, decided on 2026-12-13, is a denied network call of a command, which stops the build at once, as [Network policy of commands](#network-policy-of-commands) says. Kizz cannot tell whether a failed task failed because something it looked for was missing (`ENOENT`) or for another reason, so when a path a failed task looked for appears, the task runs again, because that path is no longer missing. When a pass runs nothing and failures remain, the build stops and fails. This first version of the rule will be refined later. |
| Cached commands in output | Counted in the summary, and listed only with `--verbose`. |
| Remote cache | Not wanted: a shared remote cache is more trouble than it is worth. |
| `.kizz.json` | A project file that preloads kizz with what it would otherwise discover or infer, starting with the learned build order. The cache cannot be committed, so a CI run without one would lose the learned order and rediscover it over extra passes. The file is a hint and not configuration: an invalid file is ignored with a warning, and nothing in it can break or bound a build. Kizz reads and writes it only in the directory where kizz runs, because the directory a build starts in changes the discovered order, and that file is never a dependency of any step or task. See [Preload file](#preload-file). |
| Moving a project | Rebuilds it until output restoration exists. |
| Container layers | Layer reuse is keyed on what each layer step read. |
| Cache cleanup | `kizz cache clean` removes entries for files and dependencies that existed but no longer exist, without asking, because the worst case is a rebuild. `kizz cache reset --all` wipes the whole cache, and `kizz cache reset [path]` wipes everything recorded under a path or the current directory. Both resets ask for confirmation, which `--yes` skips, and refuse to run without a terminal unless `--yes` is given. There is no separate `kizz clean`. |

Network assets were decided on 2026-11-25, and [Network assets](#network-assets) describes them.
Quoted sentences are the user's own words.

| Topic | Decision |
| --- | --- |
| Fetch crates | The tracer's pattern again: `kizz-fetch` is the interface and has no network dependency; `kizz-fetch-net` holds the real fetchers, and only the binary depends on it and registers them; `kizz-core` depends on `kizz-fetch` only, and its tests use the fake fetcher of `kizz-fetch`. |
| Fetcher contract | Two operations: `resolve`, the cheap check against the previous validator, which answers "unchanged" or a new validator and revision, and `get`, which streams one file to a sink. A tree also lists its entries. A fetcher is stateless and decides no policy: the caller supplies the previous validator, and the store keeps the bytes. |
| Schemes | `https` and `http`; `github`, for single files through the GitHub API; `git+https`, `git+ssh` and `git+file`, with `git` as an alias of `git+https`; and `s3`. A registry fixed at compile time maps each scheme to its fetcher, and an unknown scheme is an error that lists the supported ones. |
| URL grammar | `//` separates a repository from the path inside it. `?ref=` names a branch, a tag or a full commit ID, and `github` and `git+` URLs require it: there is no implicit default branch. A short name resolves as a tag first, then as a branch. |
| Trees | A `git+` or `s3` source whose path ends in `/` is a tree, and any other `git+` or `s3` source is one file. An `https` or `http` URL is always one file, whatever its path ends with. Asking for a file where upstream has a tree, or the reverse, is an error that says to add or remove the `/`. |
| Immutable sources | A `ref` that is a full commit ID, and a `fetch()` with `sha256=`. Once stored, they are never checked again. Everything else, tags included, is mutable. |
| Canonical URL | The URL without its fragment, with the scheme and host lower-cased and `git://` rewritten to `git+https://`, is a source's cache identity. Credentials are never part of an identity. For `git+ssh` the user name is part of the address, not a credential (`git+ssh://git@host/org/repo.git` and `git+ssh://host/org/repo.git` log in as different users and are different sources), so the canonical URL keeps the user name and never holds a password. For every other scheme (`https`, `http`, `git+https`, `git`, `git+file`, `github`, `s3`) the canonical URL holds no userinfo at all, neither user name nor password, because either can be a token. The fetcher still connects with the URL as written. Wherever kizz prints a URL or stores one for display, a password is redacted, and for the schemes other than `git+ssh` the whole userinfo is redacted. The fragment is never sent anywhere. |
| Fetch store | "Fetch and load cache in the cache like everything else. That way if multiple runs pull the same file, it's pulled once and reused everywhere, as long as it's the exact same URL/tag/etc. If it changes, it changes once and then is used everywhere." The fetch store shares the cache's lock and identity, so it cannot be seeded from another machine, and `--offline` works only where the content was fetched before. |
| Once per build | The first use of a mutable source in a kizz process checks upstream, and every later use in that process reuses the result. One build sees one snapshot of each source, and the files taken from one repository and `ref` in a build come from one commit. |
| `ttl` | An argument in the script only: an integer of 0 or more seconds, by default 0. A source checked successfully at most `ttl` seconds ago is not checked again. Kizz has no TTL option or environment variable of its own. |
| `on_failure` | `"fail"`, the default, `"warn"` or `"reuse"`: "their build, their policy". It applies only when the store holds a copy and upstream gave no answer. A definite answer, such as not found, always fails the task. |
| Remote `load()` | A `load` target with a scheme is a remote module, fetched through the fetch store before the program runs. Its canonical URL and source are part of the task program hash, as a local module's path and source are. Relative loads inside it resolve against its own location. |
| Fragment options | The URL fragment of a remote `load()` carries `ttl` and `on_failure`, with `${VAR}` and `${VAR:-default}` expanded from the caller environment, "like any other env var kizz recognizes". "load fragments don't impact the cache, they are runtime options, like `--offline` is; changing the URL outside the fragment affects the cache." Expansion exists in that fragment and nowhere else. |
| `fetch()` | "For fetch it should be told where to store it. The cache then can track that as an output. This doesn't need any strace." `fetch()` writes through the machinery of `fs.write`, is not a step, and is not traced. |
| Mirroring | "The only place a set of files works is s3 or git, where you could say get the whole tree under this path, and put it HERE." "Tree fetch SHOULD mirror the upstream. We should discourage pollution by mixing extra files with tree fetched ones." "If mirroring would delete an UNTRACKED file that didn't come from the fetch, we should immediately stop and complain so the user can fix it." |
| Vendoring | `vendor=True` keeps a committed mirror, with `.kizz.vendor` in its root: "a list of all files which should be in this vendored tree now, synced with the last vendor operation", with one SHA-256 hash per file. The file is the mirror's record, in place of the cache's. |
| `--offline` | On `kizz build` and `kizz run` only: kizz checks no source upstream and uses what the store holds. "--offline doesn't mean block any commands that do network from doing network access." Without a stored copy, an existing destination is used read-only and nothing is recorded: with `sha256=` it is checked against the hash, a match used with no warning and a mismatch failing with both hashes; otherwise it is used unverified, with a warning. |
| Reset and mirrors | "If they cache-reset which would leave dangling mirrored files they should opt in and say yes leave dangling mirrored files": `kizz cache reset` asks, or takes `--remove-mirrors` or `--keep-mirrors`. "`--yes` is opt in no prompting, you get what you asked for." It is the one case in which a cache command changes project files. |
| Credentials and transport | Ambient, from the caller environment, and never stored, printed or part of an identity: GitHub tokens, static AWS keys, the `git` binary with the caller's ssh agent and credential helpers, the system trust store, and the usual proxy variables. No AWS profiles, SSO, instance roles or assumed roles. |
| Explanations | Each task's fetches are recorded with the task, with how kizz decided each, and `kizz why` and the report of `kizz run --output` show them. A changed remote module gets a loud notice. |

The output of a build was decided on 2026-12-01, and [Output of a build](#output-of-a-build) describes it.

| Topic | Decision |
| --- | --- |
| Build output | Printed success pollutes the context of an AI agent that reads the build, so `kizz build` prints like a normal build tool: one line for each task that ran, with its steps under it, one line that counts the fully cached tasks, failures and warnings held and printed once when the build ends, and one stable final line. A build shows no live command output, and `stream = True` is live under `kizz run` only. This replaces one line per command with a one-line reason, failures printed when they happen, and warnings repeated in the summary. |
| Statuses | Each line that ran shows a status from one fixed, documented vocabulary; `--explain` and `kizz why` keep the full reasons. |
| `print()` | Held: shown under `--verbose` and with a failing task's block. `print(..., debug=True)` prints at once, on standard error, with the task, the location and the pass. |
| Terminal | Color, a live status line and the banner only when standard output is a terminal. |
| Machine format | `kizz build --json` and `--output=<file>` write documented JSON Lines records. |

Access kinds in explanations were decided on 2026-12-03,
and [Access kinds of a changed input](#access-kinds-of-a-changed-input) describes them.
The user objected that an explanation calls a path that was only probed, and never read, an input that changed,
and asked that the two be told apart, because that helps the user decide whether a path is safe to exclude,
which the tool cannot decide.

| Topic | Decision |
| --- | --- |
| Access kinds | Every changed path in an explanation names how the command used it first, from a fixed vocabulary (`read`, `exec`, `list`, `xattr`, `probe`, `missing`, `write`, and `unknown` when no kind is recorded), then the concrete change, field by field where kizz compared fields. |
| Exclusion | Kizz never decides whether excluding a path is safe. It shows what the command did with the path, and the reference has a table of what each kind means for excluding it. |
| Everywhere | The kinds appear in `kizz why`, `--explain`, the `--verbose` detail, the one-line reason of `kizz run`, the status counts, and the records of `kizz build --json` and `kizz run --output`. |

Interactive tasks were decided on 2026-12-04, and [Interactive tasks](#interactive-tasks) describes them.
The user asked: "`kizz run` needs an interactive mode so on a runnable target we can add interactive=true
and kizz wont capture stdinput and streams output. ... you can only use \"interactive\" on targets that have no groups,
(they cant run in a build and be interactive)."
And: "the task should be marked interactive, and run should also mark interactive runs.
It should be an error if run sets interactive=true but the target isnt marked interactive.
And it should be an error if the target is interactive
but also part of a kizz build group. kizz list should show you the runnable tasks and that they are interactive or not."
On the terminal check: "it should immediately fail at the task level if it cant be interactive (no stdin, etc)".
Later the same day: "oh, to be clear, interactive should DISABLE the tracer and caching for a task altogether."
And: "run(interactive=true) means the run has control of stdin,
and streams stdout. run without it has not stdin. the task being interactive allows this at all,
and ALL run's within it are not tracked or cached."

| Topic | Decision |
| --- | --- |
| Task option | `interactive=true` marks a task interactive. It requires `name=` and no targets; otherwise it is a configuration error, exit status 2, that names the file and the line. It accepts only `true`. An interactive task is never part of a build. |
| Command mark | `run(..., interactive=True)` marks one command: it has the terminal as its standard input, output and error. In a task not marked interactive it fails the task and names the call. In an interactive task, an unmarked `run()` has `/dev/null` or the text of `stdin=` as its standard input and is captured as usual. |
| The terminal | An interactive command has kizz's standard input, output and error, and kizz captures nothing of it. It stays in kizz's process group and session, so it is in the terminal's foreground group when kizz is; kizz never calls `tcsetpgrp`. Signals reach it as they reach the program of `kizz execute`, whose machinery it reuses. |
| Tracing and caching | Every command of an interactive task, marked or not, is untraced and never cached, as with `untraced=True` and `always=True`: no cache check, no record reused, also not that of an identical command earlier in the same run. It runs every time it is reached and is recorded with no observed accesses, so `kizz why` shows it as untraced because the task is interactive. The flag of a marked command stays a value of the step key. |
| Result | Empty output in the shape that `capture` gives; `rc`, `signal` and `expect` work; `cached` is always `False`. |
| Refused combinations | `stdin=` with `interactive=True` fails the task. `untraced=True` and `always=True` in an interactive task are no error and change nothing. `kizz run --quiet` and `kizz run --output` are usage errors, exit status 2, for an interactive task. |
| Terminal check | Made once, when `kizz run` has selected an interactive task, before any of its program runs. Standard input that is not a terminal fails the task with exit status 1, whether or not the program would reach an interactive command. |
| Signals | While an interactive command runs, kizz drops `SIGINT` and `SIGQUIT` and forwards `SIGTERM` and `SIGHUP` once; a forwarded one interrupts the run, with exit status 130, once the command has ended. Outside an interactive command, signals are handled as in any run. |
| `kizz list` | Every task with a name ends its line with `; runnable, interactive` or `; runnable, not interactive`. |
| Cost | The step key's context version and the store's schema version rise once, so every command runs once more after the upgrade, and a cache of an older kizz is refused. |

The network policy of commands was decided on 2026-12-13,
and [Network policy of commands](#network-policy-of-commands) describes it.
The user agreed the design with the orchestrator on that day and then answered its open items:
the option and the variable that name DNS servers add to each other,
kizz's own commands get `network = True` only where they need the network and later allow-lists,
and the UDP probe of `getaddrinfo` may use port 0.
On 2026-12-15 the user added blocks of addresses in CIDR form to the rules, as the row "CIDR rules" says,
made the name cache TTL aware, as the row "Name cache and activation" says, and decided that kizz is not service aware,
as the row "Service knowledge" says.
On 2026-12-16 the user agreed the design "kizz: in-process DNS interception for `run()` commands" with the orchestrator,
and [DNS interception](#dns-interception) describes it.
Every DNS query of a traced command ends in an endpoint of kizz that belongs to that command, which decides, answers, records,
and feeds the command's live allow-list.
The rows "DNS interception", "DNS answering", "Live allow-list",
"Resolver-bypass sockets and encrypted DNS" and "Names looked up" record it,
and each row that it contradicts is amended in place with that date.

| Topic | Decision |
| --- | --- |
| Scope | Only commands that a task program starts with `run()` are checked; kizz's own network use, for its name lookups, `fetch()` and remote modules, is trusted and never restricted. Only IPv4 and IPv6 are governed, and Unix sockets keep their record and their warning. An untraced command is not checked, by definition, and needs no `network = True`. There is no backward compatibility: no environment variable and no warn mode, and `network = False` now blocks. Since the decision of 2026-12-18, Unix sockets are governed by `sockets`, not by `network`, and their warning is gone. |
| Three modes | `network = False`, the default, denies every IPv4 and IPv6 network call other than DNS: the call is skipped, the command's process tree is killed at once, the whole build is cancelled and the denial is reported. Since 2026-12-16 DNS under `False` is trapped instead: every query is answered REFUSED, recorded and logged, and it no longer kills the command. A list of rules allows only the listed destinations, protocol and port aware; anything else is denied the same way. Since 2026-12-16 a list no longer adds UDP and TCP port 53 to the nameservers of `/etc/resolv.conf`: DNS interception replaces that allowance. `network = True` keeps the earlier behavior for every other call: no checks, any traffic, and connections only recorded and shown by `kizz why`. Since 2026-12-16 it is no longer "any traffic" for ports 53 and 853 and the resolver sockets: its DNS is intercepted and forwarded only to an allowed DNS server, and port 853 and the `systemd-resolved` and `nscd` sockets are refused softly. Since the decision of 2026-12-18, the resolver sockets are left to `sockets` in every `network` mode, whose default `False` refuses them softly like any other Unix socket. |
| Rule syntax | `[PROTO:]HOST[:PORT]`, with `TCP`, `UDP` or `ANY` in any case, by default `ANY`, and port 443 by default. IPv6 needs brackets with a port. An invalid rule, a wildcard domain included, is a Starlark error with its location. A TCP rule blocks UDP to its address and the reverse; MPTCP counts as TCP, other protocols match only `ANY`, and an IPv4-mapped IPv6 address matches as IPv4. Since 2026-12-16 no DNS server needs a rule of its own, because every port 53 query is intercepted; a rule that allows an address on port 53 makes it an allowed DNS server, to which kizz may forward a query. A UDP `connect`, which sends nothing, is allowed when any rule allows its address for any protocol and its port is a port that a rule allows for that address, or 0. |
| CIDR rules | Decided on 2026-12-15. `HOST` may be a block of addresses in CIDR form: `TCP:140.82.112.0/20:22`, `ANY:192.30.252.0/22` (port 443 by default), and IPv6 in brackets, `UDP:[2a0a:a440::/29]:443`, or bare without a port. A block matches every address in it, and an IPv4-mapped IPv6 destination matches as IPv4. A block whose host bits are set, a prefix longer than 32 or 128, a prefix on a host name, and a block of IPv4-mapped IPv6 addresses are Starlark errors; wildcard names stay rejected. The matching is in `AllowList`, and the probe rule works with blocks too; since 2026-12-16 a block that allows port 53 makes its addresses allowed DNS servers, in place of the port 53 allowance. A block is never looked up and never enters the name cache. |
| Name cache and activation | One in-memory name cache per invocation, shared by all steps; concurrent requests for a name share the lookup in flight, and it grants nothing. The cache is TTL aware, as the user decided on 2026-12-15: a lookup gives each address with the TTL of its record, every TTL has a floor of 30 seconds, and a step that needs a name whose latest answer is older than half its TTL looks it up again. Old addresses stay valid until their own TTL has fully expired, so a step's list holds the union of all unexpired answers, which overlap. Only a step whose cache check missed warms its names or looks them up again, and an unresolved name fails that step before its command starts. The step's allow-list holds only its own rules' addresses, with their protocols and ports, and travels in its run request. Since 2026-12-16 the list is live: it is seeded at activation and only grows while its command runs, as the row "Live allow-list" says. A cache hit runs nothing: no lookup and no check. Nothing looks a name up in the background, and the cache is never stored. |
| DNS servers | hickory-dns, on a tokio runtime on its own thread, with the system configuration, and DoT and DoH through `aws-lc-rs`, as the fetchers use it. The interface crate is `kizz-resolve`, and `kizz-dns` holds the hickory implementation, on which only the binary depends. The system resolver is always used. `--dns-server` on `kizz build` and `kizz run`, and `KIZZ_DNS_SERVERS`, add servers: the two are additive, kizz uses the union of both, and neither replaces the other. These servers serve kizz's own lookups. Since 2026-12-16 they, the nameservers of `resolv.conf`, and under a list an address that a rule allows on port 53, are the allowed DNS servers: kizz forwards a command's intercepted query to the server it asked only when that server is one of them. |
| Enforcement | `RunRequest` carries `NetworkAccess`: `Deny`, `AllowAll`, or `Allow` with an allow-list; the matching is pure, in `kizz-trace`. Under `Deny` and `Allow` the tracer reads the socket's protocol at the call's entry; a destination that is not allowed skips the call with `EACCES`, kills the tree at once and reports the denial. After an allowed `connect` the peer must equal the approved destination, or since 2026-12-16 the endpoint of a redirect. A non-native socket call is a denial. `AllowAll` takes the earlier path for every other call; since 2026-12-16 it still redirects port 53, rewrites reply sources, and refuses port 853 and the resolver sockets softly. Since the decision of 2026-12-18, the resolver sockets are refused only when the request lists them, which only `kizz execute` does, and the request also carries a `SocketAccess` for Unix sockets, checked in every `network` mode. |
| Engine and reporting | A denial kills the command and cancels the whole build through the existing cancellation: no further step runs, the build fails, and the report names the step, the program, the protocol, the address and port, and the step's rules. A denied run stores no record. The warning for network or socket connections now concerns Unix sockets only. The observation report gains protocol and denial fields, as live data only. Since the decision of 2026-12-18, the warning for network or socket connections is removed: a Unix socket is either allowed by `sockets` or refused softly and reported. |
| No database change | The policy is never in the step key, never stored, and in neither the step specification record nor the step record. It adds no change to the schema, connection records stay address and port, and changing a step's list or the DNS servers never invalidates a cached step. Since 2026-12-16 the step record also stores the names that the command looked up, as optional fields appended after the last index, with no schema change: they record what the command did, like its connections, and are not the policy, never in the step key and never part of the cache check. |
| Service knowledge | Decided on 2026-12-15. Kizz is not service aware: it has no builtin that knows GitHub or any other service. Knowledge of services, such as the address blocks of GitHub's Meta API, lives in Starlark scripts under the repository's `stdlib/`, built only on kizz's generic primitives (`fetch()`, `fs.read_json()`, `json`), which a project loads as a local or remote module; they are not embedded in the binary. A service whose ranges are static just lists them. See [The standard library](#the-standard-library). |
| Standard library license | Decided on 2026-12-16. Every file under `stdlib/` is licensed under Apache-2.0, with `stdlib/LICENSE` holding its text, so that projects can load or copy the scripts without AGPL obligations; the rest of kizz stays AGPL-3.0-only. |
| DNS interception | Decided on 2026-12-16 (D1, D2). When a traced command starts, kizz gives it a DNS endpoint of its own on `127.0.0.1` and `[::1]`, UDP and TCP, on ephemeral ports, so every query is attributed to its command; untraced commands have no interception and no checks. A `connect`, `sendto`, `sendmsg` or `sendmmsg` to port 53 of any address, UDP or TCP, has its destination rewritten in tracee memory, same family and length, to the endpoint before the call runs, through `/proc/<pid>/mem`, and restored at the call's exit; `msg_name` likewise. On unconnected sockets a `recvfrom`, `recvmsg` or `recvmmsg` whose source is the endpoint has it rewritten back to the original server. The peer check treats a redirect as expected. An IPv6 nameserver without `[::1]` is refused softly (`ECONNREFUSED`). The writes are race-safe, restored, and never panic. |
| DNS answering | Decided on 2026-12-16 (D3), with the user's reading A1. `hickory-proto` gives the wire format; there is no `hickory-server`. Under a list, an A or AAAA question for a listed name or an allowed alias is answered from the shared name cache, whatever server was asked, with the remaining TTL, and its addresses join the live list with the rule's protocol and port before the reply is sent; another type is forwarded to the asked server when it is an allowed DNS server, and otherwise to the system nameservers. Under `network = True` and in `kizz execute` every question is forwarded to the asked server when it is allowed, and answered REFUSED as "not an allowed DNS server" otherwise. An unlisted name is REFUSED and recorded, like probing a missing file, and never stops the build; under `False` every name is REFUSED. CNAME and HTTPS/SVCB alias targets of an allowed answer become queryable, and SVCB `ipv4hint` and `ipv6hint` addresses are allowed. Each distinct name is recorded once for each step, with a count. |
| Live allow-list | Decided on 2026-12-16 (D4, D5), with A2. A command's allow-list is a `DashMap` from address to protocols, ports and source name, written by its DNS endpoint and read by the tracer at each check. An address is allowed when the command's own lookup of a listed name or allowed alias returned it, when the warm name cache holds it for a listed name, or when a listed IP or CIDR rule matches it; protocol, port and probe matching are unchanged. Kizz still warms every listed name before a step whose cache check missed, which covers `/etc/hosts`, `nss-myhostname`, mDNS and DoH; the list is seeded from it at activation, and a check that finds nothing re-reads the cache for the step's names without a lookup. Entries are only added while a command runs. |
| Resolver-bypass sockets and encrypted DNS | Decided on 2026-12-16 (D6, D7). In every mode a `connect` to the `systemd-resolved` varlink socket `/run/systemd/resolve/io.systemd.Resolve` or to the `nscd` socket (`/run/nscd/socket`, `/var/run/nscd/socket`) is refused softly with `ECONNREFUSED`, so glibc falls back to `files` and `dns`; `KIZZ_ALLOW_NSS_RESOLVE` and `KIZZ_ALLOW_NSCD_SOCKETS`, documented in the environment reference and not in the step key, turn either off. A `connect` or send to TCP or UDP port 853 (DoT, DoQ) is refused softly in every mode, `True` included; DoH on port 443 cannot be told apart and is covered by the live list and the warm cache. Since the decision of 2026-12-18, the hard-coded refusal is replaced by `sockets` for builds and `kizz run`: with the default `sockets = False` these sockets are refused like any other Unix socket, so glibc still falls back to intercepted DNS. `kizz execute` keeps refusing them, always, and allows and records every other Unix socket. `KIZZ_ALLOW_NSS_RESOLVE` and `KIZZ_ALLOW_NSCD_SOCKETS` no longer exist. Encrypted DNS stays as decided. |
| Names looked up | Decided on 2026-12-16 (D8), with A3. For each command kizz reports each distinct name, its answered addresses or REFUSED with the reason (unlisted, `network = False`, or not an allowed DNS server), and its count, up to 1024 distinct names for one command; past them, a lookup of a name that the record does not hold is only counted, in one saturating overflow count of the lookups that were not kept, and changes no answer or grant. It annotates connections and denials with the name they came from, in every mode. They appear in live output, in the observation report, and in the step record as optional fields shown by `kizz why`. DNS is never a dependency: names and lookups are never in the step key or the cache check. |

Unix sockets, the kinds of standard input and the inline-shell check were decided on 2026-12-18.
The user agreed the design "kizz: `sockets=`, `stdin` and `fs.file()`, inline-shell check" with the orchestrator,
then answered its open questions: `kizz execute` keeps refusing the resolver sockets (Q1),
and a socket that the command's own tree bound is always allowed (Q4); every other default was accepted.
Phases 31, 32 and 33 of the [implementation plan](#implementation-plan) build it.
Crate versions stay frozen while they are built; the work is then released as kizz 0.1.1,
each library crate that it changed gets one patch bump from its own version, an unchanged crate keeps its version (Q27),
and the demo is recorded again after the bump.
Each row that it contradicts is amended in place with that date.

| Topic | Decision |
| --- | --- |
| `sockets` | `run()` gains `sockets`: `False`, the default, `True`, or a list of patterns; it mirrors `network`, and `network` then covers IPv4 and IPv6 only. Under `False` or a list, a `connect` to a Unix socket that no pattern matches is refused softly: `ECONNREFUSED`, recorded as a soft refusal and reported in the report, `kizz why` and verbose output like other soft refusals; the command is not killed and there is no denial. A Unix datagram `sendto` to a path, such as `/dev/log`, a `sendmsg` and a `sendmmsg` are handled the same way, and a `sendmmsg` with one destination that is not allowed is refused whole (Q8). Under `True` every Unix socket is allowed and recorded, with no warning. A `connect` or send whose destination the tracer cannot read keeps the behavior of `network`: it runs under `network = True` and is denied under `False` or a list (Q6). `sockets` is not in the step key and is never stored as a policy. |
| Socket patterns | Globs over the socket path that the kernel will reach (Q5, amended by D-C5.1 of 2026-12-18): under a pattern list the tracer resolves the path that the command gave, a relative `connect` from the working directory, within the thread's root (`/proc/<tid>/root`), with every `..` and every symbolic link resolved, the final component included, by `openat2` with `RESOLVE_IN_ROOT`, and the patterns see only that path; `*` does not cross `/`, `**` does, and `?` and `[...]` as usual. A path that cannot be resolved (missing, unreadable, a loop of links, a thread that is gone) is refused softly. Where `/var/run` is a link to `/run`, a pattern must name `/run`, which matches both spellings. The record, `kizz why` and the reports keep the path as given and add the resolved path when it differs, an optional appended field that no key or cache check reads. A link or directory swapped between the check and the `connect` is a documented limit. A path pattern starts with `/`; an abstract socket is written `@name`, and its glob applies after the `@` to the escaped form that kizz prints, each byte that is not printable ASCII as `\xNN`, with `**` like `*`. Anything else, and an invalid glob, is an error at evaluation with its source location. `~` and variables are not expanded. A path that is not valid UTF-8 matches no pattern and is allowed only by `True`. An empty list equals `False`. |
| Own sockets | Q4, answered on 2026-12-18. The tracer follows the `bind` of a Unix socket by any process of the command's tree. On a successful `bind` it records the bound path with the device and inode numbers of the socket file, or the abstract name. A later `connect` or send to that path is allowed and recorded, never refused, while the path resolves to the same device and inode numbers; an abstract name that the tree bound is allowed by name. The rule applies under every `sockets` mode. A path that an outside process bound again, with another inode, falls under the policy. `bind` itself is never refused. |
| Socket refusals | The refusal kind `UnixSocket`, shown as `Unix socket not allowed` and `unix_socket` in JSON (Q7). The Unix sockets that a run refused are stored in its step record as an optional appended field, at most 1024 distinct sockets and an overflow count, and `kizz why` lists them; the other soft refusal kinds stay live only (Q2). A refused socket gives no build warning: the warning kind for network or socket connections is removed, and a refusal shows under `--verbose`, in the observation report and in `kizz why` (Q3). |
| Resolver sockets | The special case goes away for builds and `kizz run`: no hard-coded refusal of the `systemd-resolved` and `nscd` sockets, and no `KIZZ_ALLOW_NSS_RESOLVE` or `KIZZ_ALLOW_NSCD_SOCKETS` anywhere, in the code, the environment reference or the tests. `kizz execute`, a probe and not a secure command, keeps refusing the four sockets softly, always and with no variable, with the kind `resolver_socket`, and allows and records every other Unix socket (Q1); its request carries the four paths, no build request carries any, and that list is checked before everything else, the own-socket rule included. `stdlib/os/linux.star` (Q9) gains `resolver_sockets()`, which returns the four paths; allowing them lets lookups bypass the DNS interception: under a list of network rules the connections are still checked through the warm-cache fallback, and under `network = True` those lookups are not recorded. `stdlib/os/linux.star` starts with the Apache-2.0 header, as every file under `stdlib/` does. |
| Limits of `sockets` | Not covered: sockets inherited already connected, `socketpair`, and a socket inherited already bound or bound without a name. `bind` and `listen` are never refused. The file of an own socket can be replaced between the check and the kernel's lookup, an inode number can be reused after the tree's socket is gone, and an abstract name stays allowed for the rest of the run. |
| SSH agent | `stdlib/os/linux.star` also gains `ssh_agent_sockets()`: the value of `env.caller("SSH_AUTH_SOCK")` when it is set, with its glob characters escaped, then `/run/user/*/ssh-agent.socket`, `/tmp/ssh-*/agent.*` and `/run/user/*/gnupg/S.gpg-agent.ssh` (Q10). `github_release` and `github_unrelease` take `sockets = None`, which means `False`, and pass it to their `git push` and `git ls-remote` only; kizz's `release` and `unrelease` pass `sockets = ssh_agent_sockets()`. Every task of kizz's own build passes under the default, observed with `-v why`. |
| The `file` type | `fs.file(path)` creates a Starlark value of type `file`, with the path relative to the task directory like other `fs` paths (Q11). It takes one positional string, records no access and does not check that the path exists; it has the attribute `path`, the string as written; `str()` gives the path and `repr()` gives `fs.file("...")`; two files are equal when their paths are, and it is hashable; it works while a module loads and exists only while its task runs. A `file` is not accepted among the positional arguments of `run()`. |
| Paths that accept a `file` | Every path-taking parameter (Q12): `path` of `fs.read`, `fs.write`, `fs.read_json`, `fs.write_json`, `fs.exists` and `fs.list`; `fs.file` itself, which returns an equal file; `path` of `env.load_file` and `env.read`; `to` of `fetch`; and `cwd` and `stdin` of `run`. The pattern of `fs.glob`, `ignore` and `track` patterns, `load()` module names, URLs and the arguments of a command are not paths and are unchanged. Amended 2026-12-18 by the answer to CA-18.1: `path` of the new `fs.executable` accepts a `file` too. |
| `stdin` kinds | `run(stdin=...)` accepts text, UTF-8 as before, bytes, passed unchanged, or a `file`, which kizz opens as the command's standard input without reading it into memory. Bytes literals and the `bytes` type of starlark-rust are enabled under the existing dialect with no new dependency, or bytes come only from results and a clarification is recorded (Q13). `fs.write()` takes no bytes and there is no `fs.read_bytes()` (Q25). `interactive = True` with any `stdin` stays an error. |
| A `stdin` file | Its path is resolved against the task directory, not against `cwd` (Q15). Before the command starts the engine checks that it is a readable regular file, and otherwise fails the step with `run(): stdin file <path>: <reason>`, storing what a command that did not start stores. The tracer opens it read-only as descriptor 0 and reports it as a read with its first-read state, so the cache check and the changed-after-read check treat it like any file the command read, and `ignore` patterns apply to it. It is not hashed into the step key, which gets only its kind and path. An untraced command gets the file the same way and records nothing. The explanation that `stdin` changed gains optional fields for the old and new kind and path: text renders as before, bytes as `<N bytes>`, and a file as its path (Q16). |
| Binary output | `run_result` gains `stdout_bytes` and `stderr_bytes` with `capture = "split"`, and `output_bytes` with `capture = "merged"`: the raw captured bytes (Q14). `dir()`, `hasattr` and `getattr` know them, and reading one does not check the result; they are not in `str()`, not in equality and not in the JSON encoding of `json.encode()` and `fs.write_json()`. |
| Inline-shell check | At task evaluation, never at trace time, a `run()` whose program is a shell and which is given an inline script is an error unless `inline_shell_reason` gives a reason; the `sh -c` children of build tools are never checked, and a shell on a script file is not affected. Detection is broad and best-effort (Q18): the program's base name, at any path, is `sh`, `bash`, `dash`, `zsh`, `ksh`, `mksh`, `ash` or `fish`, or `busybox sh` or `busybox ash`, after a leading `env` with its options (`-i`, `-u NAME`, `-C DIR`, `--`; `-S` is not unpacked) and `NAME=value` arguments; no other wrapper is looked through. Options are scanned up to the first operand or `--`; `-o`, `+o`, `-O`, `+O`, `--rcfile` and `--init-file` take an argument; an inline script is a short option group that contains `c` (`-c`, `-ec`, `-euxc`), `fish`'s `--command`, `-C` and `--init-command`, `-s`, or no script operand with a `stdin` of text or bytes. `-s` counts only with a `stdin` of text or bytes; a shell that reads a `file` on standard input, or has neither operand nor `stdin`, is not checked (Q17). The check applies to every `run()`, `interactive` and `untraced` ones included. Interpreters such as `python -c` and `node -e` are not checked now. |
| `inline_shell_reason` | A string of at least 20 characters, Unicode scalar values, after trimming white space; a shorter one is an error of `run()` that says so. Given on a call that is not an inline shell, it is accepted and ignored, not stored and not listed (Q19). It is not in the step key; `kizz why` and verbose output show it, and `kizz why --inline-shell-reasons [<target>]` lists, for the tasks of the most recent build under the target, each step with a reason: the task's `file:line` and name, the step number, the command and the reason (Q20). A changed literal reason changes the task program hash, so its step runs again; a reason computed from a value outside the program can be stale in a cached record, as the reference says. The error message names `https://sakura-industries-llc.github.io/kizz/guide/recommended-usage/#prefer-steps-to-inline-shell-scripts` and says to add a reason only if the step cannot be expressed as steps or doing so is worse (Q21). |
| Kizz's own shells | `sh -c 'command -v "$1"'` in `build/common.star` is replaced by a `which(tool)` function built on `env.get("PATH")` and `fs.exists()`, with no new builtin (Q23). Amended 2026-12-18 by the answer to CA-18.1: `run()` of a path that is not executable fails the task, so `which()` uses a new generic builtin, `fs.executable(path)`, which is `True` when the path, following symbolic links, is a regular file that kizz may execute, is `False` otherwise and for a missing path, and is recorded like `fs.exists`; so `which()` skips what `command -v` skips. A test fixture whose shell is the subject or the simplest stand-in for a build tool keeps it with a truthful reason, one wording for each test file, and another is rewritten to a plain command (Q22). A documentation example whose point is not the shell is rewritten to a plain command with the same output, and otherwise given a reason (Q24). Any other inline shell in `kizz.md`, `build/`, `stdlib/` and the test fixtures is fixed or given a real reason. |
| Documentation | A section "Prefer steps to inline shell scripts" in the guide's recommended usage says why steps chained through files under `tmp/` or `stdin` beat pipes and inline scripts, gives the alternatives for the common uses of `sh -c`, and says when an inline shell is still right. The reference documents `sockets`, the `stdin` kinds, `inline_shell_reason`, `fs.file()`, the `file` type, the binary fields and the listing, and the environment reference loses the two variables. The sentence of `starlark.md` "Use `run("sh", "-c", "...")` for shell features" becomes a pointer to that section. A `process()` builder, which chains pending commands with `add()` through real pipes and runs them with `process.run([...])`, is deferred until a need appears (see [later extensions](#later-extensions)). |
| Storage | No schema change: `SCHEMA_VERSION` stays 31 and the step key's context version stays 6. The step specification record gains optional appended fields for the `stdin` bytes, the `stdin` file and the inline-shell reason, and the step record one for the refused sockets; a record of kizz 0.1.0 still decodes. The step key keeps the encoding of a text `stdin` and of none, so every existing key stays; bytes are encoded as a CBOR byte string, and a file as a two-element array of its kind and path bytes, which no text or bytes value encodes to. |
| Crate boundaries | `kizz-trace` holds the socket access of a request, `SocketAccess` with `Deny`, `AllowAll` and `Allow` of a `SocketPolicy` trait, compared by identity, with no new dependency; `kizz-trace-linux` holds the soft refusal and the own-socket rule; `kizz-core` holds the patterns, with `globset`, and the parsing of `run(sockets=...)`. |

The agent skill was decided on 2026-12-19.
The user agreed the design "kizz: `kizz skill`" with the orchestrator, and the defaults of its implementation questions apply.
Phase 34 of the [implementation plan](#implementation-plan) builds it.
It ships in the unreleased kizz 0.1.1: no crate version changes, and there is no schema change and no step-key change.
No decision of an earlier date changes.

| Topic | Decision |
| --- | --- |
| `kizz skill` | `kizz skill` prints the full agent skill for kizz to standard output: its front matter, a concise body, and the version of the running kizz. The source holds the placeholder `{{kizz_version}}` exactly once, in a body line directly under the front matter and the copyright comment, and the output is the source with the placeholder replaced by the crate version, byte for byte otherwise. A user who wants a frozen or customized copy runs `kizz skill > path/SKILL.md` and edits it. It needs no `kizz.md`, reads and writes no cache, and never prints the banner, like `kizz completions`. Exit status 0 on success, also when the installed file is already the stub; 2, with `error: ...` on standard error, for `--force` without `--install`, for an existing file that differs without `--force`, and for a directory or file that cannot be created, read or written. The messages, on standard output, are `wrote <path>` after a write and `<path> is already the kizz skill stub` when nothing was written; the refusal names the path and `--force`; nothing else is printed. Errors are in the style of the other commands, and `kizz skill --help` and completion work. |
| The stub and `--install` | `kizz skill --install <dir>` takes a skills directory and writes the stub to `<dir>/kizz/SKILL.md`. `<dir>` and `<dir>/kizz/` are created when missing, parents included, and a relative `<dir>` is relative to the current directory. The stub has the same `name`, `description` and `license` as the full skill and a body of a few lines that tells the agent to run `kizz skill` first and to treat its output as the authoritative, current guide; it states no rule of kizz, names no version and has no placeholder, so it never goes stale. An existing file is refused unless `--force` is given; a file whose bytes equal the stub is left alone, with status 0, with or without `--force`. An existing `SKILL.md` is compared through a symbolic link; a path that is not a regular file after following links counts as different and is never read. Writing follows the rule of `--output`, through the same `replace()`: an existing path is written in place, through a link, keeping its inode, mode and links, and a missing path is created through a temporary file and a rename. |
| Front matter | The front matter is the first bytes of each text, `---` and a newline, holds exactly `name`, `description` and `license`, each a plain scalar on one line, with no quotes, no colon followed by a space and no space followed by `#` inside a value, and ends with `---`. `name` is `kizz`; `description` says when to use the skill: working with `kizz.md`, `run()`, kizz builds and caching, or kizz errors, in at most 1024 characters. Tests parse these lines by hand, and no YAML dependency is added. |
| Content of the skill | It is loaded into an agent's context, so it is short: at most 120 lines and 8000 bytes, with `##` headings and no level-1 heading. It gives the mental model (traced commands, caching for each step, `kizz.md` with fenced `starlark` blocks, the step key and the cache check); the rules (one `run()` for each command, `fetch()` for downloads, steps chained through files under `tmp/` or `stdin=` and no pipes, Starlark for logic, `expect=`, the `network` and `sockets` lists, and `inline_shell_reason` only as a last resort); the workflow (`kizz build fix ci` as the gate, `kizz run`, `kizz why`, `-v` and `--explain`, and `kizz execute` to probe an unknown command); the common errors and their meaning (a denied network call, a refused socket, the inline-shell error, an unchecked exit); and links to the documentation site. Every statement is taken from the reference and the guide, and none invents an option, a command or a behavior. |
| Source and embedding | The full skill is `crates/kizz/skill/SKILL.md` and the stub `crates/kizz/skill/stub.md`, both tracked and embedded with `include_str!`; `kizz skill` prints the rendered full skill and `--install` writes the stub unchanged. Only the `kizz` crate changes, and no dependency is added. The texts are checked by the gate's Markdown and spelling tasks like any tracked Markdown file; if a task rewrites or rejects one of them, or the stub of kizz's own repository, the source text is corrected until a gate run leaves it unchanged, and no exclusion is added, so the embedded bytes are the bytes that a clean gate leaves. |
| License of the skill | Both texts are Apache-2.0, like the standard library: the front matter field `license: Apache-2.0`, and directly after the closing `---` the comment `<!-- Copyright (c) 2026 Sakura Industries LLC. SPDX-License-Identifier: Apache-2.0 -->`, so the front matter stays first. `crates/kizz/skill/LICENSE` is a byte copy of `stdlib/LICENSE`, and `AGENTS.md` gains a rule for the files under `crates/kizz/skill/` and for `.agents/skills/kizz/SKILL.md` beside the rule for `stdlib/`; they have no AGPL header. The crate's `license` field stays, and kizz itself stays AGPL-3.0-only. |
| The page of the site | `build/gen_skill_docs.py`, with the AGPL header, the Python standard library only and `--out` like `build/gen_stdlib_docs.py`, generates `docs/content/skill/_index.md` from `crates/kizz/skill/SKILL.md` and the version in `crates/kizz/Cargo.toml`, not by running `kizz skill`, because the gate runs the installed kizz, which can be older. The page is a section of its own, titled "Agent skill" with weight 6 at the URL `/skill/`: Zola front matter, a "Generated from ... Do not edit by hand" comment, a short fixed introduction that names `kizz skill` and `kizz skill --install`, and the body of the skill verbatim, without its front matter and with the placeholder replaced. The task `skill-docs` of `kizz.md`, tagged `docs` and `ci`, runs it. Like `docs/content/stdlib/`, the directory is ignored in `.gitignore` and excluded in `.rumdl.toml`, `cspell.json` and `ruff.toml`, and tracked pages link to it with `@/skill/_index.md`. The command-line reference documents `kizz skill`, the section "Working with AI agents" of the recommended usage points to it, and `README.md` gains a short section on installing the skill. |
| Kizz's own repository | `.agents/skills/kizz/SKILL.md` is the stub that `kizz skill --install .agents/skills` writes, committed and never edited by hand; no skill that a user wrote is overwritten. `AGENTS.md` gains one short paragraph: an agent that works on `kizz.md`, the build or a kizz error runs `kizz skill` first, and after a change of the stub the command is run again with `--force`. |
| Tests of the skill | The front matter parses and is first; the standard output of `kizz skill` equals the embedded text, rendered; the version stamp equals the crate version; `--install` creates `<dir>/kizz/SKILL.md`, refuses a different file without `--force`, overwrites it in place with `--force`, and succeeds without writing when the file is identical; the generated page, built with `python3 -I build/gen_skill_docs.py --out` into a temporary directory, ends with exactly the body that `kizz skill` prints; the committed stub equals what `--install` writes. A mention check reads every inline code span and every line of a fenced `sh` or `text` block that starts with `kizz`, in the full skill and the stub: each command must be one that the help of `kizz` or of its parent lists, each flag must be in the help of that command or the global help, and a bare flag must be in the help of at least one command; every link to the documentation site must name an existing page under `docs/content/` and, with a fragment, an existing heading, and a link to the generated `/skill/` page is not allowed. Bpaf's dynamic completion offers `skill`, `--install` and `--force` with no new script, and the value of `--install` completes paths. The spelling and Markdown checks pass. |

Cache clones were decided on 2026-12-14, in the agreed design "Kizz: per-run cache clones with merge-back",
and [Cache clones](#cache-clones) describes them.

| Topic | Decision |
| --- | --- |
| Clones | Parallel `kizz build` and `kizz run` invocations on one cache never wait for each other for a whole build, and never start from an empty cache. Each takes `kizz.lock` briefly, clones the canonical database into `<cache>/clones/<uuid>/`, builds against its clone, and merges its changes back under `kizz.lock` when it ends. `fetch/` and `outputs/` stay shared. |
| Merge | For each key that the clone wrote or deleted, the value with the newest stamp wins, whole, with its metadata. Reset and delete markers count as stamps. The merge is idempotent. |
| Failed merges | A permanent failure drops the clone with a notice; a possibly temporary one leaves it for the next lock holder, at most 3 attempts. A merge failure never changes the exit status of the build. |
| Crashed runs | The next lock holder recovers the clones of crashed runs: `kizz build`, `kizz run` and `kizz cache optimize` merge them, `kizz cache clean` and `kizz cache reset` delete them unread. |
| Compaction | After a merge, kizz compacts only when the top-level table count exceeds a limit or 6 hours have passed since the last compaction. `kizz cache optimize` compacts fully on demand. |
| Step metadata | Step records carry when the step last ran and was last restored, its run and hit counts and its cumulative run time; `kizz why` shows them. |
| Cost | The store's schema version rises, so a cache of an older kizz is refused. |

## Purpose and principles

Kizz is a build engine for Linux.
It runs small Starlark programs found in `kizz.md` files, traces every command those programs run,
and records what each command actually touched as that command's dependencies.
Nobody declares dependencies; kizz observes them.

* Builds are fast, cacheable and reliable without hand-written dependency lists.
* Builds are not hermetic.
  Kizz does not sandbox or constrain anything, apart from the network access of traced commands,
  which the [network policy of commands](#network-policy-of-commands) governs since 2026-12-13;
  containers are the answer when isolation is wanted.
* Anything read during the build is an input.
  Kizz is oblivious to why something was read.
* Kizz has no knowledge of tools.
  Tools that make themselves uncacheable are reported, not special-cased.
* The user drives exceptions, never dependencies.
* Every decision is explainable: kizz can say exactly what changed and why it ran a command.
* Discovery and build identity never depend on git or on a repository.
  The build starts in the current directory.
  Git is one transport for [fetched sources](#network-assets), needed only by builds that use `git+` URLs.
* Behavior kizz cannot observe (time, randomness, network, anything that is not a file access) is assumed absent.
  The user marks the commands that break that assumption.
  Network access that kizz performs and validates itself, for remote modules and `fetch()`, is the exception.
  A command's own IPv4 and IPv6 network access is not left to that assumption:
  it is denied unless the command's `network` argument allows it, as [Network policy of commands](#network-policy-of-commands) says.

## Scope

### Version 1: the core builder

The first version is the builder engine: it discovers tasks, runs their programs, runs and traces their commands,
caches the results, and explains every decision.
It ships as one command, `kizz`, with subcommands; commands planned for later are present as stubs.
`kizz execute` runs any command and reports what it touched, without a `kizz.md` and without the cache.
`kizz run` runs one task by its name, as a command runner, with the same cache.
It can give the commands of an [interactive task](#interactive-tasks) that are marked `interactive=True` the terminal.
[Network assets](#network-assets) extend it: remote Starlark modules, `fetch()` of files and mirrored trees, vendoring, `--offline`,
and the cache options that go with them, built in phases 11 through 21.
`kizz build` also keeps the learned task order with the project, in the [preload file](#preload-file) `.kizz.json`.

### Later extensions

These build on the core and come after it:

* Container image building, including the layer reuse from the original outline, keyed on what each layer step read.
* Parallel execution of independent tasks behind `kizz build --parallel`, scheduled from the learned dependency graph.
* Relocatable caches, so a project that moved to another path can reuse its cache entries
  (in-place output restoration is already implemented).
  A smaller step toward this, deferred until a user has a concrete need for it: `kizz cache copy <src> <dst>`,
  which copies the records under one path to another, such as a new Git worktree,
  rewriting the path prefix in each record and its step key; `kizz cache reset <dst>` already removes them again.
* An aarch64 tracer.
* A working `kizz graph`, which is a stub in version 1.
* A loud helper warning for `kizz.md` files that git might ignore.
* More sections of `.kizz.json`, preloading other things that kizz would otherwise discover or infer.
* A local override for remote URLs, which would let a build use a local copy in place of a source.
* AWS credentials beyond static keys: profiles, SSO, instance roles and assumed roles.
* A `process()` builder, deferred until a need appears: it chains pending commands with `add()`, connects them with real pipes,
  and runs them with `process.run([...])`.
  The decision of 2026-12-18 prefers steps chained through files or `stdin` to pipes for now.

### Non-goals

* Operating systems other than Linux.
  The only concession is a clean module boundary, so the core logic does not depend on how commands are run or traced.
* Build daemons, such as the Gradle or Kotlin daemons or an `sccache` server.
  Their work happens outside the traced process tree, so it cannot be tracked.
  Builds that need them should use another tool.
* Sandboxing, hermeticity, or restrictions on which paths a build may use.
* Built-in knowledge of any tool.
* A shared remote cache, which is more trouble than it is worth.
* Trees from plain HTTP, through WebDAV or HTTP directory listings: a tree comes from git or S3 only.
* Trees over `github://`, which serves single files; `git+https://github.com/owner/repo.git//path/` serves a GitHub tree.
* A `--ttl` option or a TTL environment variable of kizz itself: `ttl` is an argument in the script only.

## Command line

```text
kizz [--color auto|always|never] [--quiet] [--no-banner] [-v | --verbose] <command>
```

Version 1 implements these commands:

* `kizz build <targets>` runs the tasks for the targets in the current directory and below.
  `<targets>` is one target or a union joined with `+`, such as `ci+check`.
  A task that matches several selected targets runs once.
  Without a target, `kizz build` exits with an error that lists the available targets.
  A build tries every task, even after a failure, and `--explain` prints the full reason for every command, cached ones included.
  A denied network call of a command is the one failure that stops a build at once,
  as [Network policy of commands](#network-policy-of-commands) says.
  `--sequential`, the default, runs one task at a time; `--parallel` exits with an error until parallel execution exists.
  `--fail-unchecked` fails a task whose command exited with a non-zero code that the task never checked
  (see [Exit codes and failure](#exit-codes-and-failure)).
  `--cache-unknown-syscalls` caches the results of commands that made a system call that the tracer does not know,
  which are not cached by default; kizz warns about them either way (see [The Linux tracer](#the-linux-tracer)).
  `--offline` stops kizz's own fetches from checking upstream: remote modules and `fetch()` use what the cache holds.
  It never blocks the network access of commands, and never allows it either (see [Working offline](#working-offline)).
  `--dns-server SPEC` adds a DNS server for kizz's own lookups of the names in `network` lists; it is repeatable,
  takes a comma list, and adds to `KIZZ_DNS_SERVERS` and the system resolver (see [DNS servers](#dns-servers)).
  `--json` writes the [machine format](#machine-format) to standard output in place of the text.
  `--output=<file>` writes the same records to `<file>`, while standard output keeps the text.
  `--no-preload` does not read the [preload file](#preload-file) `.kizz.json`, and `--no-save-preload` does not write it.
  `--max-passes=N` bounds the number of passes, as [Order of execution](#order-of-execution) says.
  N is a whole number of at least 1; `0`, a negative number or anything else is a usage error, with exit status 2,
  before anything runs.
  Without it, the limit is 10 when the order of the selected tasks is learned,
  and otherwise the larger of 10 and one more than the number of selected tasks.
* `kizz why [--cached=<true|false>] [path | <kizz.md>:<line>]` prints why each command ran or was cached in the most recent build,
  how each ended, and what each task fetched, for tasks under `path`, which defaults to the current directory.
  `<kizz.md>:<line>` selects the one task whose block opens on that line, and shows the whole stored output of each step.
  `--cached=true` selects tasks whose commands were all cached, and `--cached=false` selects tasks with any command that ran.
  Tasks with no commands are shown when the filter is omitted.
* `kizz list [targets]` lists discovered tasks with their file, line, heading, targets and options, plus any discovery warnings.
  The line of every task that has a name, which `kizz run` can run,
  ends with `; runnable, interactive` or `; runnable, not interactive`, as [Interactive tasks](#interactive-tasks) shows.
* `kizz cache clean` removes stale entries from the shared cache, and `kizz cache reset` wipes the entries under a path,
  or the whole cache with `--all`, after confirmation (see [Cleaning up the cache](#cleaning-up-the-cache)).
  When a reset would leave mirrored files without a record, `--remove-mirrors` deletes them and `--keep-mirrors` keeps them.
  `kizz cache optimize` merges the clones that crashed runs left and compacts the database
  (see [Cleaning up the cache](#cleaning-up-the-cache)).
* `kizz execute --output=<file> -- <program> [arguments...]` runs any program and reports what it touched in `<file>`.
  `--compact` combines the observations of every process, and `--json` writes JSON instead of text.
  It needs no `kizz.md` and no cache; see [Observing any command](#observing-any-command-with-kizz-execute).
  It has no `--offline`, because it runs no task program and fetches nothing.
* `kizz run [--quiet] <name> [-- <arguments>...]` runs the task named `<name>` once, showing each command and its output live.
  For an [interactive task](#interactive-tasks), the commands marked `interactive=True` get the terminal,
  and `--quiet` and `--output` are usage errors.
  `--quiet` prints in the format of a build instead, with no live output.
  `--no-cache` runs every command, and `--explain`, `--fail-unchecked`, `--cache-unknown-syscalls`,
  `--offline` and `--dns-server` work as for `kizz build`.
  It has neither `--no-preload` nor `--no-save-preload`: it neither reads nor writes `.kizz.json`.
  It has no `--max-passes`, because it runs its task once.
  See [Running one task with kizz run](#running-one-task-with-kizz-run).
* `kizz skill [--install <dir> [--force]]` prints the agent skill for kizz, with the version of the running kizz.
  `--install` writes instead a stub that defers to `kizz skill` to `<dir>/kizz/SKILL.md`,
  and `--force` overwrites a different file there; a file that is already the stub is left alone.
  It needs no `kizz.md` and no cache, and never prints the banner, as the decision of 2026-12-19 says.
  It exits with 0 on success, and with 2 for `--force` without `--install`, for a different file without `--force`,
  and for a file or directory that cannot be created, read or written.

Parsed but stubbed, in the same style as the cbork CLI stubs: `kizz graph` and `kizz image` (container images).

Every command styles its output with `console`, and [Output of a build](#output-of-a-build) says what a build prints.
`kizz execute` never prints the banner, writes nothing to standard output, and writes only its fatal errors to standard error.

Exit status: 0 on success, 1 when a task fails, 2 for usage or configuration errors, and 130 when interrupted.
A build or run that a denied network call stopped exits with 1, never with 130, even when an interrupt came at the same time.
`kizz execute` exits with its program's status instead, as [Observing any command](#observing-any-command-with-kizz-execute) says.

### Output of a build

`kizz build` prints like a normal build tool.
Printed success pollutes the context of whoever reads the build, an AI agent included, so a build that works says little:
one line for each task that ran, with its steps under it, and one line that counts the tasks that were fully cached.
Failures and warnings are held until the build ends and printed once, after the progress lines, and one stable final line ends it.
A build shows no live output of its commands.

This is the output of a build, piped, with a task that ran, a failing task, fully cached tasks and an unchecked exit:

```text
test  kizz.md:258  changed (3 read, 1 probe)  OK  41.2s / 1m12s
  step 1  cargo test --workspace --all-features  OK  41.2s / 1m12s
lint  kizz.md:180  pass 2  new  FAIL  3.4s
  step 1  cargo clippy --workspace -- -D warnings  FAIL  3.4s
ok: 14 tasks unchanged  0.3s
━━ FAIL lint  kizz.md:180  pass 2  step 1 ━━
command: cargo clippy --workspace -- -D warnings
cwd: .
exit: 101 (expect accepts 0)
output:
  error: unused variable: `x`
   --> src/lib.rs:4:9
  error: could not compile `demo` (lib) due to 1 previous error
error: kizz.md:184: exit code 101 rejected by expect = [0]
  in lint, kizz.md:184
warning: 1 unchecked non-zero exit (--fail-unchecked fails it); first: kizz.md:258; details: kizz why kizz.md:258
build failed: 16 tasks, 1 failed, 2 ran, 14 cached  44.9s
```

#### Progress lines

* A task that ran has one line, `task  file:line  [pass N]  status  OK|FAIL  this-time[ / last-time]`,
  followed by one line for each of its steps that ran, indented by two spaces: `step N  command  status  OK|FAIL  time`.
* A status is printed once.
  When a task has exactly one step line and that step's status equals the task's status,
  the step line is printed without its status: `step N  command  OK|FAIL  time`.
  With two or more step lines, a fetch line, or a step status that differs from the task's, every step line keeps its status.
* Fields are separated by exactly two spaces when standard output is not a terminal, with no padding,
  so piped output is stable and short.
  On a terminal the time field is right-aligned to the terminal's width,
  and a line too long for that keeps two spaces before the time.
* `task` is the task's display name: its `name=`, else its heading, else `file:line`.
  `file:line` is the path of its `kizz.md` relative to the current directory and the line of its opening fence.
* The pass field, `pass N`, follows `file:line` only for a run in pass 2 or later.
  No line narrates the passes; `--explain` does.
* A step's command is its argument vector joined with spaces, on one line: control characters are escaped,
  and a command longer than 72 characters is cut in its middle to 72: its first 36 characters, `…`, and its last 35,
  so that the program and the last arguments stay visible.
  Lengths are counted in characters, not bytes, and a cut never splits a character.
* A fetch is a step line only when it changed files or failed:
  `fetch  <kind> <canonical URL>  <what changed or the error>  OK|FAIL  time`.
  The fetch is named by its kind and canonical URL, the URL in backticks as in every line that names a fetch,
  and its text is the one-line output of a fetch: how many files it changed, written and removed,
  as `changed N files (W written, R removed)`, or the error.
* A task ran in a pass when a command of it ran, a fetch of it changed files or failed, its program changed a file,
  or it failed in a way not already shown in an earlier pass.
  Its lines are printed when that run of the task ends.
  Cached steps of a task that ran have no line.
* A task that never ran in the build is fully cached.
  Fully cached tasks have no line of their own: `ok: N tasks unchanged  T` counts them, once,
  after the last progress line and before the failures, and is left out when N is 0.
* With `--verbose`, each fully cached task has its single line, with status `unchanged`, in place of being counted only,
  and each cached step of a task that ran has a step line with status `cached`.
* With `--verbose`, the detail of each status ([Statuses](#statuses)) is printed once,
  under the progress line that carries the status: under a step line, indented by four spaces, or under the task line,
  indented by two, when its one step line is printed without its status.

An example: a task `build-release` whose one step could not be cached last time,
because 2 files that the command read were changed by something else while it ran.
By default:

```text
build-release  kizz.md:12  uncacheable (2 files)  OK  41.2s
  step 1  cargo build --release  OK  41.2s
```

With `--verbose`, the step's `started` line, its step line and its output come first, then the task line,
and the detail follows the task line:

```text
build-release  kizz.md:12  uncacheable (2 files)  OK  41.2s
  ran because:
    the previous run could not be cached: 2 files changed after the command read them:
      `Cargo.lock`: changed by something else while the command ran
      `src/generated.rs`: changed by something else while the command ran
```

Twelve more lines follow, one for each of the other files, since a list of 20 or fewer is printed whole.

#### Statuses

The status of a line comes from one fixed vocabulary.
A status is the short status kind alone, or the kind with one count in parentheses:

| Status | When |
| --- | --- |
| `new` | The step has no record: it never ran. |
| `changed (<counts>)` | Inputs changed: for each summary access kind with at least one changed path, in strength order, the count and the kind, such as `changed (2 read, 1 probe)` or `changed (1 missing)`. |
| `program changed` | The task program changed. |
| `args changed` | The arguments changed. |
| `env changed (N variables)` | The environment changed: N variables were added, removed or changed. |
| `options changed (N options)` | N run options changed, among `cwd`, `stdin`, `capture`, `ignore`, `track`, `timestamps`, `machine` and `untraced`. |
| `machine changed (N names)` | The machine state that the step names changed: N values. |
| `always` | The command is marked `always`, its task `cache=never`, or `kizz run --quiet --no-cache` was given. |
| `untraced` | The command runs untraced. |
| `uncacheable`, `uncacheable (N files)`, `uncacheable (N system calls)` | The previous run could not be cached; the count is of the files that something other than the command changed while it ran, after the command read them, or of the system calls that the tracer does not know. |
| `failed before` | The task fails again from the cache without running a command. |
| `denied` | The tracer denied a network call of the command, which its `network` argument does not allow: the build stopped, and the run stored no record. |
| `unchanged` (task), `cached` (step) | Nothing changed: the result comes from the cache. |

* The count is present whenever the reason has a list, with the singular for one, such as `env changed (1 variable)`,
  and absent otherwise.
  A status never holds a path, a name, a value, a reason phrase or a parenthetical for a path.
* The counts of `changed` are by summary access kind: each is `<n> <kind>`, the kind never in a plural form, joined with `, `,
  in strength order, and together they count every changed path of the reason.
* A step with several reasons shows the first, in the order of this table, and its count counts only the list of that reason;
  `options changed` counts every changed run option.
* A task's status is the status of its first step that ran.
  A task that ran no command shows `failed before`, `program changed` when its program changed a file or fails outside a command,
  or `changed (N files)`, with the files of its first fetch that changed files, when only a fetch changed files.
  That count is of the files that the fetch wrote, not of inputs, so it has no kinds.
  The fetch's own line keeps its text, `changed N files (W written, R removed)`.
* The detail of a status is its reason and its list, as [Explaining decisions](#explaining-decisions) formats it.
  It is printed only under `--verbose`, by `--explain` and by `kizz why`, never on a progress line.

#### Times

* A step's time is how long its command ran, as the store records it;
  its `last` time is the duration of the record that the cache check compared it with, when there is one.
* A task's time is the sum of the times of its steps that ran, fetches included;
  its `last` time is the sum of the `last` times of those steps, shown only when every command among them has one.
* `/ last` is shown only when the two differ by more than 20% of the larger and by more than 1 s.
* Times read `0.4s`, `41.2s`, `1m12s` or `1h02m`.
  A step time under 0.1 s is left out, with its separator.
* The time of the `ok:` line is the time kizz spent on those tasks, and the time of the final line is the whole build's.

#### Streams

* Everything that reports the build goes to standard output, in this order: progress lines, the `ok:` line, failure blocks,
  warning lines and the final line.
* Standard error holds kizz's own errors and notices: usage and configuration errors, a cache that cannot be used,
  the notice that kizz waits for the cache lock, the interruption notice, and the questions of `kizz cache reset`.
* The one line of a task program that goes to standard error is a `print(..., debug=True)` line,
  so it is never part of the report of the build or of its machine format.

#### Failures

Only tasks still failing when the build ends are failures.
A task that failed in an early pass and passed later is an intermediate failure:
it appears only in its progress lines and as a count on the final line.
Failures are held, never printed while the build runs, and printed once when it ends,
in the order in which the tasks failed in the last pass.
Each failure is one block:

```text
━━ FAIL lint  kizz.md:180  pass 2  step 2 ━━
command: cargo clippy --all-targets
cwd: .
exit: 101 (expect accepts 0)
looked for and did not find:
  `target/x`
  `Cargo.toml.orig`
print: lint: starting
output:
  … last 40 of 212 lines; full output: kizz why kizz.md:180
  <the last 40 lines>
error: <the Starlark message and stack>
```

* The header names the task, its `file:line`, the pass and the step.
  `cwd:` is the step's working directory, and `exit:` its exit code with the `expect` that rejected it.
* A command killed by a signal shows `signal: SIGKILL`, with its signal's name, in place of `exit:`.
* A failure with no command, such as a missing `PATH`, a bad pattern, `fail()` or a script error, has no `command:`, `cwd:`,
  `exit:` or `output:` line, and its `error:` holds the Starlark location and message.
* With `--fail-unchecked`, the block lists each unchecked command with its exit and its own output section.
* The output of split capture is shown as `stdout:` and `stderr:` sections, each with its own 40-line rule.
  Output of 40 lines or fewer is shown whole, without the `…` line.
  When no stored record holds the full output, the `…` line ends with `the full output was not stored` in place of the pointer.
* The missing-path list is left out when the task looked for no path that is missing.
  Up to 5 paths, it is the line `looked for and did not find:` and then each path in backticks on its own line,
  indented by two spaces, as a [detail](#explaining-decisions) lists its entries;
  above 5 it is the one line `looked for and did not find: N paths`.
* The `print:` lines are the task's `print()` lines, and are left out when it printed none.
* A build that does not settle prints, where failures are, a held block with the inputs that keep changing and who writes them.
  Its first line says which rule stopped the build: `the build did not settle: pass K left the same tasks unsettled as pass K-1`,
  with the numbers, for the early stop, or `the build did not settle: it reached the limit of N passes (--max-passes), and pass N`
  and what that pass still did, for the limit.
  Under either it names the tasks that did work in the last pass, and the paths that keep changing with their readers and writers,
  and the files that task programs changed.
  The final line `build did not settle: …`, the exit status and the outcome of the `build` record do not change with the rule.
* A denied network call is the failure of its task, and the build stops after it.
  The block shows the step's location and command, the program that made the call, the protocol when known, the address and port,
  and the step's `network` rules.

#### Warnings

Warnings are held and printed after the failure blocks, one line for each kind that occurred, in this order:

```text
warning: <N> <kind text>[; first: <file:line>]; details: kizz why <file:line>
```

* unchecked non-zero exits, `(--fail-unchecked fails them)`;
* network or socket connections, which since 2026-12-13 counts only Unix socket connections of steps without `network = True`;
  since the decision of 2026-12-18 this kind is removed: a Unix socket is allowed by `sockets` or refused softly;
* DNS lookups refused, since 2026-12-16 the queries that `network = False` refused;
  an unlisted name refused under a list gives none;
* self-inflicted reruns;
* commands traced incompletely;
* files changed by something else during a run;
* system calls the tracer does not know, `(cached only with --cache-unknown-syscalls)`;
* fetch warnings, from the `"warn"` failure policy;
* remote modules that changed.

The pointer names the `kizz.md` and line of the first task of that kind, and the kind text is singular when N is 1.
A warning that belongs to no task, which `kizz why` cannot show, is printed whole, one line each, before the kind lines:
discovery warnings, and a target expression that selects no task.
`--verbose` prints every warning whole under its kind line, each of its lines indented by two spaces; a warning with a list,
such as the files changed by something else during a run or the connections of a step, is a [detail](#explaining-decisions),
its entries on lines of their own.
No warning is repeated: each kind has its one line.

#### Final line

The last line of standard output, in every case, is the final line:

```text
build succeeded: T tasks, F failed, R ran, C cached[; intermediate failures: N]  time
```

* The verdict is `build succeeded`, `build failed`, `build did not settle` or `build interrupted`.
  A build that a denied network call stopped ends `build failed`, also when an interrupt came at the same time.
* T is the number of selected tasks, F those failing when the build ends, R those that ran in any pass, and C those fully cached;
  every count is of tasks.
* `F failed` is always present, `0 failed` included, so the line has one shape; one task reads `1 task`.
* Exit statuses are those of [Command line](#command-line), unchanged.

#### Verbose output and `print()`

* With `--verbose`, a step that starts prints `task  step N  command  started`.
  When it ends, its step line follows, then its captured output in one piece, each line prefixed with `task: `.
* The `print()` lines of a task are printed when its run ends, with the same prefix, before its task line, under `--verbose` only;
  otherwise they are shown only in a failing task's block.
* `--verbose` keeps showing environment values in reasons.
* `print(..., debug=True)` is for working out why a script does not do what is expected.
  `debug` is a keyword-only bool, by default `False`, and any other value is a script error.
  The line is written to standard error as soon as the call is reached, and is never held:
  it appears neither again under `--verbose`, nor in a failure block, nor in the `print` field of a `failure` record.
  It reads `<task>  <file>:<line>  pass N: <text>`, where `file:line` is the location of the `print()` call,
  in the `kizz.md` block or in the module that holds it, and `pass N` is always present, `pass 1` included.
  A value of several lines gives one such line for each.
* A debug line is the same with and without `--verbose`, `--quiet`, `--explain`, `--json` and `--output`, in `kizz build`,
  `kizz run` and `kizz run --quiet`, on a terminal or piped.
  It is printed each time the call is reached, so once in each pass that runs the task's program, and `kizz run` shows `pass 1`.
* `debug` is in no step key and no stored record, and in the program hash only as part of the source text that holds it.
* Since 2026-12-16, with `--verbose`, the names that a command looked up follow the step line of a step that ran,
  one line for each name, and then its soft refusals, one line for each with its kind and target.
  Both are live data only.

#### Terminal handling

* Color: under `--color auto`, both streams are styled only when standard output is a terminal and `NO_COLOR` is unset.
  `TERM`, `CLICOLOR` and `CLICOLOR_FORCE` work as the environment reference says,
  except that the test is of standard output for both streams.
  `--color never` turns color off, and `--color always` forces it.
* `OK` is green, `FAIL` red and warnings yellow; paths and times are dim, and failure headers have bold rules.
  Statuses are colored by kind: `new` and the `… changed` kinds cyan, `always` and `untraced` magenta,
  `uncacheable` and `failed before` yellow, and `unchanged` and `cached` dim.
* Live status line: only when standard output is a terminal, and never with `--json`, one line, `running <task>: <command>`,
  cut to the terminal's width, is drawn when a step starts and erased before any other line is printed.
  It is shown with `--color never` too, since it needs a terminal and not color.
* Banner: printed only when standard output is a terminal, by every command that prints one.
  `--quiet` and `--no-banner` leave it out, `--color always` does not bring it back, and `--json` never has it.
* Piped output holds no carriage return and no escape sequence.

#### Machine format

`kizz build --json` writes JSON Lines to standard output in place of the text, and nothing else is written there.
`kizz build --output=<file>` writes the same records to `<file>`, in a directory that exists, when the build ends:
into `<file>` in place when it exists, or as a new file renamed to `<file>` when it does not, while standard output keeps the text.
Both options together write the records to both.
Under `kizz run`, `--output` and `--json` keep their meaning for the [observation report](#observation-reports),
which is a different document.

Each line is one JSON object with a `type` of `build`, `task`, `step`, `input`, `failure`, `warning` or `summary`.
The first record is the `build` record and the last is the `summary` record.
The fields of each type, each list held in one constant in the code that the documentation test reads:

* `build`: `format` (`kizz-build`), `version` (1), `targets`.
* `task`: `task`, `file`, `line`, `pass`, `status`, `ok`, `seconds`, `last_seconds`.
* `step`: `task`, `file`, `line`, `pass`, `step`, `kind`
  (`command` or `fetch`), `command`, `status`, `ok`, `seconds`, `last_seconds`.
* `input`: `task`, `file`, `line`, `pass`, `step`, `path`, `kind`, `kinds`, `change`, `detail`, `fields`, `added`, `removed`,
  `retyped`, `writer`, `self_inflicted`.
  An `input` record follows the `step` record of a step that ran, one for each changed input of its reasons, in their order.
  `kind` is the summary [access kind](#access-kinds-of-a-changed-input) and `kinds` every listed kind, as strings.
  `change` is a fixed word: `content`, `metadata`, `size`, `permissions`, `owner`, `timestamps`, `type`, `appeared`, `disappeared`,
  `entries`, `order`, `attributes` or `link_target`.
  `detail` is the text of the change as an explanation prints it, without the writer.
  `fields` lists one object for each differing field, with `name`, `old` and `new`, all strings,
  and is empty when the change has none; the reference names its members `fields[].name`, `fields[].old` and `fields[].new`.
  `added`, `removed` and `retyped` list the names of entries or attributes that appeared, disappeared or changed type,
  and are empty for any other change.
  `writer` is the text after "last written by", and `self_inflicted` is a boolean.
* `failure`: `task`, `file`, `line`, `pass`, `step`, `command`, `cwd`, `exit`, `signal`, `expect`, `message`, `missing`,
  `missing_count`, `print`, `output`, `output_lines`.
* `warning`: `kind`, `count`, `first_file`, `first_line`, `messages`.
* `summary`: `verdict`, `tasks`, `failed`, `ran`, `cached`, `intermediate_failures`, `seconds`, `status` (the exit status).
* A step whose network call was denied has the status `denied` in its `step` and `task` records,
  and its `failure` record's `message` is the denial.

A `task` record is written for every selected task, fully cached ones included, whatever `--verbose` says.
A new field or record type may appear without a new `version`, so the `input` record keeps `build.version` at 1.
`failure.output` holds the same last 40 lines as the text, and `messages` holds every warning of the kind, whole.

## Discovery

* Discovery starts in the current working directory and never looks above it.
* It finds every file named exactly `kizz.md` in that directory and every subdirectory, hidden directories included.
* It uses a concurrent directory walk of its own, on kizz's worker pool, with all filtering off.
* It does not consult git or its ignore rules: every `kizz.md` it finds is part of the build.
* Other Markdown files are documentation and are never read.
* Symbolic links to directories are followed, except a link that would make the walk recurse into one of its own parents.
  Such a link is skipped with a warning, and a `kizz.md` reached through several paths runs once,
  under the first of those paths in sorted order.
* Files are handled in sorted path order, so discovery is deterministic.

## Tasks

A task is a fenced code block in a `kizz.md` whose info string is `starlark` followed by targets, task options or both:

````markdown
## Build the library

```starlark ci check name=build
env.inherit("PATH", "HOME")
build = run("cargo", "build", "--locked", stream = True)
if build.rc != 0:
    fail("cargo build failed")
```
````

* Target names use letters, digits, `_`, `.` and `-`.
* After `starlark`, a word with `=` is a task option, and any other word is a target.
* `name=<name>` names the task, with the characters of a target name, so that `kizz run <name>` can run it.
  Each name is unique within its `kizz.md`, and a name given to two tasks of one file is a configuration error.
* `cache=never` makes every command of the task run on every build, as if each of its `run()` calls had `always = True`.
* `interactive=true` marks the task interactive, so that its `run()` calls may give a command the terminal under `kizz run`,
  as [Interactive tasks](#interactive-tasks) says.
  It accepts only `true`; any other value, `false` included, is a configuration error.
  It requires `name=` and no targets: with a target, or without a name, it is a configuration error, exit status 2,
  that names the file and the line.
  So an interactive task is never part of a build.
  A block with `interactive=true` and neither a name nor a target is that configuration error, not the warning below.
* An unknown option, an option given twice, or a value that the option does not accept is a configuration error.
* A task with a name and no targets is selected only by `kizz run`, never by `kizz build`.
* Task options are not part of the task program, so they change no step key, with one exception:
  `interactive=true` makes every command of the task untraced, and `untraced` is part of the step key,
  so adding or removing it gives each command of the task without `untraced = True` another step key.
* The nearest heading above the block is the task's heading, and output shows the task as `path/kizz.md:LINE (Heading)`.
* A task is identified by the absolute path of its `kizz.md` and its position among the task blocks in that file.
* A `starlark` block with neither targets nor a name is not a task, and kizz warns about it because it is probably a mistake.
  Its task options are still checked, so a mistake in them is still a configuration error,
  and `interactive=true` in it is the configuration error above.
* Backtick and tilde fences are both recognized.
* Each task is one Starlark program.
  The block's source plus every module it loads is the *task program*.
  The task program's hash is part of the cache key of every step in the task,
  because the program decides which commands run and in what order.
  Editing the program re-runs the task's commands.

## The task API

Task programs are Starlark, extended with functions for running commands, managing the environment, and reading and writing files.
Kizz does not run plain lists of commands.
A task program runs commands, captures their output, inspects their exit codes, and decides what happens next.

### Language

* Starlark through starlark-rust, with its extended dialect so programs can use top-level `if` and `for`.
* `fail(message)` fails the task.
  Output from `print(...)` is held: it is shown, prefixed with the task's name, or its heading when it has none, or its location,
  under `--verbose` and in a failing task's block, as [Output of a build](#output-of-a-build) says.
  `print(..., debug=True)` prints at once instead, with where it is.
* Starlark's `json.encode` and `json.decode` are available for strings.
* There is no sandbox: task programs read and write files, read the caller environment, and run any command.

### Running commands

```starlark
result = run(
    "cargo",
    "build",
    "--release",  # argv: the program, then its arguments
    stdin=None,  # text, bytes or fs.file(); None: /dev/null, or the terminal if interactive (kinds since 2026-12-18)
    env=None,  # extra variables for this run only; a None value removes a variable
    cwd=None,  # directory relative to the task directory; None means the task directory
    capture="split",  # "split": stdout and stderr separately; "merged": one stream in exact order
    stream=False,  # echo output live under kizz run; never in a build
    interactive=False,  # give this command the terminal; only in a task marked interactive=true
    always=False,  # run on every build, even when cached
    untraced=False,  # disable dependency tracing; run once per build
    network=False,  # False: deny IP network calls; True: allow any; or a list of allowed destinations
    sockets=False,  # since 2026-12-18: False: refuse Unix sockets softly; True: allow any; or a list of patterns
    inline_shell_reason=None,  # since 2026-12-18: why this step needs a shell with an inline script
    ignore=[],  # user exceptions: paths not recorded as dependencies of this step
    track=[],  # /proc and /sys files whose content counts as an input of this step
    timestamps=False,  # also compare the timestamps of what the step read, ran, listed or checked
    machine=[],  # machine and process state that counts as an input; see Machine state
    expect=None,  # None: never fail the task on exit status; or a list of acceptable exit codes
)
```

* Kizz runs the program directly, without a shell.
  Use `run("sh", "-c", "...")` when shell features are wanted.
  Since the decision of 2026-12-18, a shell given an inline script, such as `run("sh", "-c", "...")`,
  is an error at task evaluation unless `inline_shell_reason` gives a reason of at least 20 characters;
  steps chained through files or `stdin` are preferred, and a shell on a script file is not affected.
* Each positional argument is a string, or a list or tuple whose elements are strings, lists or tuples.
  Each list or tuple expands in place, in order and at any depth, so the command is the flat sequence of its strings.
  An empty list or tuple adds nothing, and each string stays exactly one argument, never split on spaces.
  So `run("echo", ["this", "is", "test"])` and `run(["echo", "this"], "is", "test")` are the same step, with the same key.
  A program can build its arguments by logic, and an optional argument can be a variable that holds `[]` when not wanted.
  After the expansion the first string is the program, and an expansion without any string fails as a call without a program.
  Any other value fails the task with an error that names its argument, its index path within the lists, and its type.
  A list or tuple that contains itself, directly or through other lists or tuples, fails the task with an error.
  An expansion that would visit more than 1,000,000 values, counting strings, lists and tuples, fails the task.
  The step key, the printed command, explanations, `kizz why`, reports and the cache all see the expanded command.
* A program name without `/` is looked up in the `PATH` of the task environment, never in kizz's own.
  Every location kizz checks is recorded as a dependency of the step, so a program that appears earlier in `PATH` re-runs the step.
  If the task environment has no `PATH`, a bare program name is an error that says to set or inherit `PATH`.
* Output is always captured, except for a command marked `interactive=True`, whose output is never captured; `capture` decides how.
  `merged` sends both streams through one pipe, so the order is exact.
* `stream = True` echoes the output live under `kizz run` only, unless `kizz run --quiet` is given.
  A build never shows live output: a step's captured output is shown with `--verbose` and with a failing task's block.
  `stream` is not part of the step key.
* `interactive = True` gives the command the terminal, under the rules of [Interactive commands](#interactive-commands).
* The result has `rc` (the exit code, or `None` when a signal killed the process), `signal`, `stdout` and `stderr`
  (with `split`), `output` (with `merged`), and `cached` (whether the result came from the cache).
* Output is decoded as UTF-8 for the program, with invalid bytes replaced; the cache stores the raw bytes.
  Since the decision of 2026-12-18, the result also has the raw captured bytes: `stdout_bytes` and `stderr_bytes`
  (with `split`), or `output_bytes` (with `merged`); they are not in `str()`, equality or the JSON encoding.
* With `timestamps = True`, a new timestamp of a file or directory that the step used runs it again,
  even when the content is the same, for tools such as `tar` and `zip` that store timestamps.
  See [Cache check](#cache-check).
* `network` is the step's [network policy](#network-policy-of-commands), decided on 2026-12-13.
  `False`, the default, denies every IPv4 and IPv6 network call: kizz skips the call, kills the command and stops the build.
  Since 2026-12-16 DNS under `False` is the exception: every query is answered REFUSED, recorded and logged, and it does not kill.
  `True` allows any traffic and only records it, as before the decision.
  Since 2026-12-16 its DNS is intercepted and forwarded only to an allowed DNS server,
  and port 853 and the resolver sockets are refused softly.
  A list of rules `[PROTO:]HOST[:PORT]` allows only those destinations.
  `network` is not part of the step key, and an untraced command is never checked, whatever it says.
* `sockets`, decided on 2026-12-18, is the step's policy for Unix sockets, and `network` then covers IPv4 and IPv6 only.
  `False`, the default, refuses softly, with `ECONNREFUSED` and without killing, a `connect` or send to a Unix socket;
  `True` allows any; a list of globs over the socket path, or `@name` for an abstract socket, allows only those.
  A socket that the command's own tree bound is always allowed, and `bind` is never refused.
  Since then `network = True` no longer refuses the resolver sockets: `sockets` decides about them.
  `sockets` is not part of the step key.
* `stdin`, since the decision of 2026-12-18, is text, bytes, or a `file` from `fs.file()`,
  which kizz opens as standard input without reading it into memory and records as an input of the step.
* `inline_shell_reason`, decided on 2026-12-18, is the reason that a shell with an inline script is right for the step.
  It is not part of the step key; `kizz why` and verbose output show it.

### Interactive commands

`run(..., interactive = True)` marks one command interactive.

* It is allowed only in a task marked `interactive=true`.
  In any other task the call is an error that fails the task and names the call, and the command does not start.
  In an interactive task, a `run()` without the mark has `/dev/null`, or the text of `stdin=`, as its standard input,
  never the terminal, and is captured as usual (`capture`, `stream`).
* Every command of an interactive task, marked or not, is untraced and never cached,
  as if its `run()` had `untraced = True` and `always = True`.
  No cache check is made, no record is reused, also not that of an identical command earlier in the same run,
  and the command runs every time its `run()` is reached.
  `result.cached` is `False` for every command of the task.
  `untraced = True` and `always = True` on a `run()` of an interactive task are no error and change nothing.
  `network`, `ignore` and `track` mean what they mean for any untraced command,
  and so do `--cache-unknown-syscalls` and `--offline`; `--no-cache` changes nothing for these commands.
  Being untraced, such a command's network access is never checked,
  as [Network policy of commands](#network-policy-of-commands) says.
* `stdin=` together with `interactive = True` is an error that fails the task.
* The command gets kizz's standard input, output and error, and kizz captures nothing of it.
  When kizz's standard output or standard error is redirected, the command inherits what kizz has.
* It stays in kizz's process group and session, as the program of `kizz execute` does:
  kizz neither moves it into a group of its own nor calls `tcsetpgrp`.
  When kizz runs in the terminal's foreground, so does the command; a kizz in the background gives a command in the background,
  which the terminal stops when it reads, as any job.
* Signals reach it as they reach the program of `kizz execute`, as [Interactive tasks](#interactive-tasks) says.
* It is untraced, as every command of its task: the untraced runner keeps the terminal for it,
  and it is recorded with no observed accesses, so that `kizz why` shows it.
* It is never cached: it runs every time its `run()` is reached.
* Its result has empty output in the shape that `capture` gives: `stdout` and `stderr` with `"split"`, `output` with `"merged"`,
  each the empty string.
  `rc`, `signal` and `expect` work as for any command, and `cached` is always `False`.
* `stream`, `always` and `untraced` change nothing for it and are no error.
  `env`, `cwd`, `expect`, `timestamps` and `machine` work as for any command, and `network`,
  `ignore` and `track` as for any untraced command: its network access is never checked.
* It differs from `stream = True`, which shows the output live while kizz captures it from a pipe:
  an interactive command sees a terminal, reads what the user types, and nothing of it is captured or stored.

### Exit codes and failure

A non-zero exit code never fails a build by itself.
The task program decides whether an exit code matters, which codes are acceptable, and what happens next.

* With `expect = None`, the default, `run()` always returns and the program inspects `rc`.
* With `expect = [0, 1]`, the task fails when the exit code is not in the list or a signal killed the process.
  Kizz then shows the command, its exit status and its captured output in the task's [failure block](#failures).
* `fail()` fails the task explicitly.
* A command's non-zero exit or signal is unchecked when its `run()` has no `expect` and the program never checks the result.
  The program checks a result by reading its `rc` or `signal`, as an attribute or with `getattr`, or by encoding it.
  Reading only the result's output or `cached` does not check it.
  `json.encode` and `fs.write_json` encode a result as an object of its attributes and their values.
  Encoding a result checks it: its exit status then leaves the program on purpose, for example in a file for a later step.
* Once the build settles, kizz warns about each unchecked command in the results that stand.
  The results that stand are those of each task's latest run or replay in the build.
  A task that runs again in a later pass replaces its earlier results, so a superseded result never warns.
  Each warning names the task, the command and how it ended, and is printed once, among the [warnings](#warnings) of the build.
  A result replayed from the cache of an earlier build warns again, and the warning says that it came from the cache.
  A build that does not settle, or that is interrupted, warns about no unchecked command.
* `kizz build --fail-unchecked` turns that warning into a task failure when the task program ends.
  Kizz then shows the command, its exit status and its captured output in the task's [failure block](#failures),
  as for an unexpected exit.
  As for any failed task, a failure that a later pass replaced does not fail the build.

### Captured output is cached and becomes a dependency

A step's exit status and captured output are stored with its cache entry.
On a cache hit, kizz returns them to the program exactly as recorded,
so the program makes the same decisions without re-running the command.

Captured output can be passed to a later step, captured and then sent rather than piped: as arguments, as `stdin`,
as environment variables, or through a file the program writes.
Arguments, `stdin` and the environment are part of the later step's cache key, and written files are recorded inputs,
so the captured output becomes a dependency of the step that consumes it.
When it changes, exactly the consuming steps run again.

### Explicit untraced execution

`run(..., untraced = True)` is an explicit exception for commands that must use ptrace themselves,
including kizz's own tracer and end-to-end tests.
Linux permits only one ptrace tracer per process.
It runs without ptrace or kizz's seccomp filter, once per build, without a cache check even if `always` is false.
Later passes return that build's result, but another build always runs the command again.
The stored result is marked incomplete and cannot be reused as a cache hit.
Only the engine's program lookup is observed; command dependencies and writes are not learned.
The engine clears its file hash cache afterwards, including after a failed command, because its writes are unknown.
The `untraced` flag is part of the step key and recorded specification.
An untraced command's network access is never checked, whatever its `network` argument says, and it needs no `network = True`,
as the [network policy of commands](#network-policy-of-commands) of 2026-12-13 says.

The platform runner preserves the exact environment, working directory, input, captured output, live echo and exit status.
An observation report explicitly says tracing was disabled and does not invent child observations.
The direct child's exit determines the result.
It leads a private process group, which receives forwarded signals, a cancellation interrupt,
and a kill after the cancellation grace period.
Remaining group members are killed when the child exits.
The group leader is kept unreaped until cleanup, so a reused ID cannot be signalled.
Only the direct child is configured to die if kizz dies abruptly.
No cleanup then signals the group, so other descendants can survive, including those that stayed in the original group.
Cancellation escalation kills both the original group and the direct child, even if it changed groups.
After the direct child ends, stdin is closed and output is drained for at most one second or until cancellation.
Any output pipes still open are closed, and the report marks output as possibly cut short.
An explicit untraced step gets no incomplete-trace warning; its report still records the disabled tracing.
Every command of an [interactive task](#interactive-tasks) runs this way, marked `untraced` or not.
An [interactive command](#interactive-commands) is the one untraced command that keeps the terminal:
the untraced runner then gives it kizz's standard input, output and error, captures nothing,
and leaves it in kizz's process group and session, as a command that keeps the terminal runs under the tracer,
so a forwarded signal reaches it and the terminal's own signals reach it directly.
Every other untraced command has captured standard streams and a private process group, as above.
Commands must keep their descendants in the group and wait for the work whose status matters.
This mode is for explicit exceptions, not build commands whose dependencies need caching or automatic ordering.

### Environment

Every task starts with an empty environment.
Nothing reaches a command unless the task puts it there, so each task is explicit about every variable its commands see.
The exact environment passed to each command is part of that step's cache key, so the environment state is tracked precisely.

* `env.caller(name, default = None)` reads a variable from the caller environment without changing the task environment.
* `env.inherit(name, ...)` copies variables from the caller environment into the task environment; unset ones are skipped.
* `env.load_file(path, defaults = {}, required = True)` reads a named dotenv file,
  fills in `defaults` for variables the file does not set, adds the result to the task environment, and returns it as a dict.
  The file is recorded as a dependency of the task.
  With `required = False`, a missing file means only the defaults apply.
* `env.read(path)` reads a dotenv file into a dict without changing the task environment.
* `env.set(name, value)`, `env.update(values)`, `env.unset(name)`,
  `env.get(name, default = None)` and `env.dict()` work on the task environment.
* `env.clear()` empties the task environment.

Dotenv files use `NAME=value` lines, `#` comments, an optional `export` prefix, and single or double quotes;
double quotes support `\n`, `\t`, `\"` and `\\`.
There is no `${VAR}` expansion, because expansion would silently pull values from elsewhere.
The URL fragment of a remote `load()` is the one place with expansion,
because its options are runtime options of the caller that never change a cache identity; see [Fragment options](#fragment-options).

### Files and JSON

Task programs read and write files directly, so a build can adapt to its own data.
Paths are relative to the task directory; absolute paths and paths outside the tree are allowed.

* `fs.read(path)` returns text, and `fs.write(path, text)` writes text, creating parent directories.
* `fs.read_json(path)` returns a Starlark value,
  and `fs.write_json(path, value, indent = 2)` writes stable JSON with a trailing newline.
* `fs.exists(path)`, `fs.list(path = ".")` (sorted names) and `fs.glob(pattern)` (sorted matches) inspect the file system.
* Since the decision of 2026-12-18, `fs.executable(path)` says whether the path, following symbolic links,
  is a regular file that kizz may execute; it is recorded like `fs.exists`.
* Since the decision of 2026-12-18, `fs.file(path)` returns a `file` value for a path, without checking or recording it.
  Every path-taking parameter, `fs.read`, `fs.write`, `fs.read_json`, `fs.write_json`, `fs.exists`, `fs.executable`, `fs.list`,
  `fs.file`, `env.load_file`, `env.read`, `to` of `fetch()`, and `cwd` and `stdin` of `run()`, also accepts a `file`.
* Writes happen only when the content differs, so unchanged files keep their timestamps.
  A write that changes a file counts as work in its pass, as a command that runs does, so another pass follows.
  Kizz records the task as the file's last writer, for the learned order and for explanations; a write to a device is no output,
  changes no file and makes no last writer ([Database](#database)).
* A task program may not write the preload file of the directory where kizz runs, `.kizz.json`: kizz owns it.
  `fs.write()`, `fs.write_json()` and every other task-program write, creation or removal of it, `fetch()` and its mirrors included,
  fail the task at that call, before anything is written, even when the file already holds exactly the text;
  see [Never a dependency](#never-a-dependency).

The task program runs on every build, so its own reads always see current data.
Kizz still records every file access the program makes, including missing files and directory listings,
and uses those records for task ordering, the dependency graph and explanations,
except the accesses to the preload file of the directory where kizz runs, which is [never a dependency](#never-a-dependency).
Whatever the program derives from its reads reaches commands through arguments, `stdin`, the environment or files,
and is tracked there.

### Fetching files

```starlark
got = fetch(
    "https://example.com/tools/schema.json",  # the source URL
    "build/schema.json",  # the destination, relative to the task directory
    ttl=0,  # seconds after a successful check during which kizz does not check again
    on_failure="fail",  # "fail", "warn" or "reuse" when upstream gives no answer
    sha256=None,  # the SHA-256 hash that a single file must have; makes the source immutable
    headers=None,  # extra request headers, for https and http only
    match=None,  # for a tree: the patterns of the files to mirror
    vendor=False,  # for a tree: keep the mirror's record in .kizz.vendor, for a committed mirror
)
```

* `fetch()` copies one file, or mirrors a tree of files, from a [source](#sources-and-urls) into the project,
  through the [fetch store](#the-fetch-store).
* It works in a task and while a module loads, as `fs` does.
* It writes as `fs.write` does: only when the content differs, and the task becomes the last writer of what it writes.
  Like `fs.write`, it may not write or remove the run directory's `.kizz.json` ([Never a dependency](#never-a-dependency)).
* It is not a step: it has no step key and is not traced.
  Commands see its results through the files that it writes.
* Its options are Starlark values, such as `env.caller()` gives; `${VAR}` in its URL is not expanded.
* [Fetching a file](#fetching-a-file), [Mirroring a tree](#mirroring-a-tree) and [Vendoring](#vendoring) give its rules
  and its result, a `fetch_result`.

### Shared code

* Common build sequences are ordinary Starlark functions, parameterized however their authors want.
* `load("path/to/lib.star", "name")` imports from a Starlark module file.
  The path is relative to the loading file, and absolute paths are allowed.
* A `load` target with a scheme, such as `git+https://host/org/lib.git//build/common.star?ref=v3`,
  is a [remote module](#remote-modules): kizz fetches it through the [fetch store](#the-fetch-store) before the program runs.
  Its URL fragment can carry the options `ttl` and `on_failure`, as [Fragment options](#fragment-options) says.
* Functions from modules act on the task that calls them: their `run()`, `env` and `fs` calls belong to that task.
* Calling `run()` while a module is being loaded, outside any task, is an error.
* Every module a task loads, directly or indirectly, local or remote, is part of the task program hash,
  so editing a shared function re-runs the commands of every task that loads it.

### The standard library

The repository's `stdlib/` directory holds reusable Starlark scripts, so that kizz itself stays unaware of services
(decision record, "Service knowledge").

* Each script is built only on kizz's generic primitives and the Starlark language; none needs a builtin of its own.
* `stdlib/service/` holds scripts for services;
  `stdlib/service/github.star` reads GitHub's Meta API with `fetch()` and `fs.read_json()`,
  and turns its address blocks into [CIDR rules](#decision-record) for `network`.
  Scripts for languages and other common things come later, in directories of their own.
* A project loads a script like any module: by local path,
  such as `load("../stdlib/service/github.star", ...)` from a file under `build/`, or as a remote module URL.
  Kizz does not embed it in the binary.
* `stdlib/README.md` describes each script and its functions.
* Every file under `stdlib/` is licensed under Apache-2.0
  (decision record, "Standard library license"),
  see `stdlib/LICENSE`, so a project can load or copy the scripts without AGPL obligations.

### Task information

These members of `task` describe the running task:

* `task.dir`: the directory of its `kizz.md`, the task directory
* `task.file`: the absolute path of its `kizz.md`
* `task.line`: the line of the block's opening fence, counting from 1
* `task.name`: the name that its `name=` option gives, or `None`
* `task.heading`: the nearest heading above the block, or `None`
* `task.targets`: the targets on the block
* `task.selected`: the requested targets that selected the task
* `task.args`: the task's arguments, as a list of strings, which is empty under `kizz build`

`task.name` was the heading before tasks had names; the heading is now `task.heading`.
The arguments are not part of the task program hash: they reach commands only through what the program does with them.

### Example

````markdown
# Server

## Release build

```starlark ci
load("../build/common.star", "go_build")

env.inherit("PATH", "HOME")
env.load_file(".env", defaults = {"GOFLAGS": "-trimpath"}, required = False)

described = run("git", "describe", "--tags", "--always", capture = "merged", expect = [0])
version = described.output.strip()
fs.write_json("dist/version.json", {"version": version})

go_build("./cmd/server", output = "dist/server", version = version)

tests = run("go", "test", "./...", stream = True)
if tests.rc != 0:
    fail("tests failed:\n" + tests.stderr)
```
````

The shared module, `build/common.star`:

```starlark
def go_build(package, output, version):
    return run(
        "go",
        "build",
        "-o",
        output,
        "-ldflags",
        "-X main.version=" + version,
        package,
        expect=[0],
    )
```

## Dependency tracking

### Tracer boundary

The core never starts a process itself and knows nothing about system calls.
It asks a tracer to run one command with an exact program, arguments, environment, working directory and `stdin`.
A request can instead let the command keep kizz's standard streams and process group, and the caller can forward signals to it.
The tracer returns the exit status, the captured output, and every path the process tree touched, with how it touched it.
A request can also ask for the process tree, which [Processes and outcomes](#processes-and-outcomes) describes.
Through the same interface, the core reads what the standard library cannot: the extended attributes of a path,
and the machine and process state that a command starts with.
The core also asks it for the name of an error number, such as `ENOENT`, to report a failed check of its own.
A request also carries the command's network access, `Deny`, `AllowAll`, or `Allow` with the step's allow-list,
and the result carries the first denial of the run, as [Enforcement in the tracer](#enforcement-in-the-tracer) says.
Version 1 has one tracer, for Linux, and tests use a fake one.
Nothing in the core changes when the tracer does.
Fetching keeps the same boundary.
The core never opens a connection and never starts a process to fetch: it asks a fetcher, through the interface of `kizz-fetch`.
The git fetcher in `kizz-fetch-net` starts the `git` helper, never the core.
Name lookups keep the boundary too: the core asks the resolvers of the `kizz-resolve` interface,
and only the binary wires in `kizz-dns`.

### The Linux tracer

* It uses `ptrace` with a seccomp-bpf filter in front.
  The filter stops the process only for system calls that touch the file system or that the tracer does not know,
  and lets everything else run at full speed.
  Seccomp alone cannot read path arguments or see results, so `ptrace` reads the path at entry and the result at exit.
* It follows the whole process tree, including threads, forks and `exec`, and the traced processes are killed
  if kizz dies (`PTRACE_O_EXITKILL`).
* A command of a build runs in a process group of its own, with pipes or `/dev/null` as its standard streams.
  A terminal's Ctrl-C then reaches only kizz, which interrupts the command exactly once.
* A command that keeps the terminal, as `kizz execute` runs it, uses kizz's standard input, output and error directly.
  It stays in kizz's process group and session, so the terminal's input and signals reach it as they would without kizz.
  Kizz captures none of its output.
  An [interactive command](#interactive-commands) keeps the terminal the same way, but through the untraced runner,
  because every command of an interactive task is untraced.
* Every command starts with an empty signal mask and the default action for `SIGPIPE`, which kizz itself ignores.
  A command of a build also starts with the default action for `SIGINT`, even when kizz inherited it ignored,
  for example as a background job of a shell without job control: cancellation interrupts the command with `SIGINT`.
  A command that keeps the terminal inherits an ignored `SIGINT`, as every other ignored signal.
* Under `ptrace`, a signal that ends a process starts the process's exit only once the tracer delivers it to a thread.
  When another thread's `exec` begins in that moment, Linux drops the signal and the new program runs.
  So the tracer notes each signal it delivers that was sent to the whole process with `kill`,
  whose default action ends the process and that the process neither catches nor ignores.
  At an `exec` of that process, which proves the signal was dropped, it sends the signal again before the new program runs,
  so cancellation's interrupt is never lost.
* A signal that kizz forwards goes to the command's first process while it lives, and then to each process still running.
* The tracer resumes a process that a stop signal stopped, since it cannot tell when `SIGCONT` would end the stop.
* At each `exec` it also records what the kernel loads without another system call: the interpreter on a `#!` line,
  the interpreters of interpreters that are scripts themselves,
  and the loader that an ELF executable names in its `PT_INTERP` program header.
  A relative interpreter path is resolved against the working directory, as the kernel resolves it.
  These paths get the exec kind when the `exec` succeeds, and a probe when it fails.
* A program that runs although the tracer cannot read it, or that is neither a `#!` script nor an ELF executable for the machine,
  marks the run as incompletely traced, since a handler such as `binfmt_misc` may run it.
* It resolves relative paths against the calling thread's working directory or the directory descriptor the call used.
* It records successful and failed calls alike; a lookup that fails with `ENOENT` is a dependency.
* An `openat2` with `RESOLVE_IN_ROOT` or `RESOLVE_BENEATH` and without `O_NONBLOCK` that fails with `EAGAIN` records nothing.
  Linux gives that error when a rename or mount anywhere on the machine races with a `..` step, and abandons the lookup.
  The caller may repeat the call, and each repeated call is recorded like any other.
  With `O_NONBLOCK`, the error can also mean that a lease refused a file that the lookup found, so it is recorded as usual.
* `io_uring_setup` fails with `ENOSYS`, so programs fall back to ordinary system calls,
  because `io_uring` operations would bypass the filter.
* System calls made through a non-native interface
  (32-bit `int 0x80` or x32) mark the run as incompletely traced: the result is not cached and kizz warns loudly.
  Under `network = False` or a list, a non-native socket call is a denial instead,
  as [Enforcement in the tracer](#enforcement-in-the-tracer) says.
* Paths are reported as absolute paths with `.` components and repeated separators removed.
  `..` components are kept, because collapsing them is wrong when part of the path is a symbolic link.
* x86_64 comes first; aarch64 is a later extension.
* Each tracked call costs two stops.
  Riker, which uses the same approach, added a preload library to avoid stops for common calls.
  Kizz measures first, and any fast path sits behind the tracer boundary.

Tracked system calls, by x86_64 name:

* opening files: `open`, `openat`, `openat2` and `creat`
* metadata and existence: `stat`, `lstat`, `newfstatat`, `statx`, `access`, `faccessat`, `faccessat2`,
  `file_getattr` and `name_to_handle_at`
* file systems: `statfs`, and `fstatfs` on the file system behind a descriptor
* watches: `inotify_add_watch` and `fanotify_mark`
* extended attributes: `getxattr`, `lgetxattr`, `fgetxattr`, `getxattrat`, `listxattr`, `llistxattr`, `flistxattr`, `listxattrat`,
  `setxattr`, `lsetxattr`, `fsetxattr`, `setxattrat`, `removexattr`, `lremovexattr`, `fremovexattr` and `removexattrat`,
  those on a descriptor resolved to the path behind it
* links: `readlink`, `readlinkat`, `link`, `linkat`, `symlink` and `symlinkat`
* directory listings: `getdents` and `getdents64`
* programs: `execve` and `execveat`
* working directory: `chdir` and `fchdir`
* changes: `rename`, `renameat`, `renameat2`, `unlink`, `unlinkat`, `rmdir`, `mkdir`, `mkdirat`, `mknod`, `mknodat`, `truncate`,
  `chmod`, `fchmodat`, `fchmodat2`, `chown`, `lchown`, `fchownat`, `utime`, `utimes`, `utimensat`, `futimesat` and `file_setattr`
* descriptor-based changes: `ftruncate`, `fchmod`, `fchown` and `fallocate`, resolved to the path behind the descriptor
* sockets: `bind`, `connect`, `sendto`, `sendmsg`, `sendmmsg`, `recvfrom` with a source address, `recvmsg` and `recvmmsg`

Reading or listing extended attributes records the xattr kind, also when the call fails
because the attribute does not exist (`ENODATA`), the buffer is too small (`ERANGE`) or the file system has none (`EOPNOTSUPP`):
each of those answers depends on the attributes.
Setting or removing an attribute is a write.
`file_getattr` and `name_to_handle_at` record a probe, and so do `inotify_add_watch` and `fanotify_mark`, which watch a path.
`file_setattr` is a write; the file attributes that `file_getattr` returns, such as the immutable flag, are not compared.
`statfs` and `fstatfs` record a probe; the figures they return, such as free space, are not compared.
Binding a Unix socket to a path writes the path, and connecting or sending to one probes it,
so a missing socket is a dependency like a missing file.
`connect`, and `sendto`, `sendmsg` and `sendmmsg` with a destination, also record the step's connections:
each IPv4 or IPv6 address and port whatever the outcome of the call, and each Unix socket, by path or abstract name,
unless its path was not found.
Other socket families, such as netlink, which talks to the kernel, are not recorded.
Since the decision of 2026-12-13, the tracer also enforces the request's network access at the entry of `connect`, `sendto`,
`sendmsg` and `sendmmsg`, as [Enforcement in the tracer](#enforcement-in-the-tracer) says.
Since the decision of 2026-12-16, in every mode, it redirects port 53 to the command's DNS endpoint,
rewrites the source of a reply from it, and refuses port 853 and the resolver sockets softly,
as [DNS interception](#dns-interception) says.
Since the decision of 2026-12-18, the tracer also applies the request's socket access to the Unix destinations of those calls,
in every `network` mode, refusing softly one that is not allowed,
and it follows `bind` so that a socket that the command's own tree bound is always allowed;
the resolver sockets are refused only for `kizz execute`.
This is the tracer's one write to tracee memory: it rewrites a destination or source address, same family and length,
through `/proc/<pid>/mem`, and restores the original bytes at the call's exit.

System calls that mark the run as incompletely traced, by x86_64 name:

* opening by handle: `open_by_handle_at`
* changing the root: `chroot`, `fchroot` and `pivot_root`
* mounting: `mount`, `umount2`, `fsopen`, `fsconfig`, `fsmount`, `fspick`, `move_mount`, `open_tree`,
  `open_tree_attr` and `mount_setattr`
* mount namespaces: `unshare`, `setns`, `clone` and `clone3`
* other uses of a path: `uselib`, `acct`, `quotactl`, `quotactl_fd`, `swapon` and `swapoff`

The first four groups can change what a path means, so the paths kizz recorded may not be the ones the command used.
The last group uses a path in ways that kizz does not record: loading a library, writing process accounting,
and managing disk quotas or swap space.
A process that makes one of them marks the run when it makes the call, whether or not the call succeeds.
`unshare`, `clone` and `clone3` count only with the flag for a new mount namespace, `CLONE_NEWNS`,
and `setns` only when it can enter a mount namespace: with that flag, or with no namespace type.
The result is not cached, and kizz warns loudly and names the call.

Kizz needs Linux 5.4 or later: the tracer collects its first process by descriptor (`pidfd_open` and `waitid` with `P_PIDFD`).
Since the decision of 2026-12-18, a `sockets` pattern list resolves socket paths with `openat2`, from Linux 5.6;
on an older kernel every socket path under a list is refused softly.
The own-socket rule records a bound socket only after the tracer copies it with `pidfd_getfd`, also from Linux 5.6;
on an older kernel a command's connection to a socket that it bound itself is refused softly, under the default and under a list.
The tracer knows the native system calls of the x86_64 table of Linux 7.3, numbers 0 through 336 and 424 through 472.
Those that this section does not name run without a stop,
so a file-system operation that none of the named calls makes is not recorded.
Any other native number is an unknown system call, which a newer kernel may have given a meaning the tracer cannot judge.
The filter stops for it, and the tracer reports its number when a process makes it, then lets the call run.
By default, a run that makes an unknown system call is treated as incompletely traced: its result is not cached.
`kizz build --cache-unknown-syscalls` caches such a result anyway.
Either way, kizz warns, naming the command and each unknown call by number, among the [warnings](#warnings) of the build;
`kizz why` lists the unknown calls of each step that made any.
The option is not part of the step key, so a result cached with it is reused by later builds with or without it,
until something that the step recorded changes.

### Processes and outcomes

A request can ask the tracer for the process tree of the run, besides the combined accesses that builds record.
Builds never ask for it, so they record and compare exactly what they did before.
`kizz execute` asks for it, and so does `kizz run` when it writes a report.
Neither the tree nor its outcomes are stored in the cache.

* Each traced process is a thread group: its threads fold into it.
* A process has a number, unique within the run, its process ID, and the number of the process that created it.
* Processes are numbered from 1 in the order the tracer saw them start, and process 1 is the command.
* A process ID that the system gives to a new process within the run starts a new process, so two processes never merge.
* A process lists the programs it ran, in order, and the status it ended with, when the tracer saw it end.
* A program is the path that an `exec` named, resolved as its observation is, with the arguments that the call passed.
* A process created by a fork, a vfork or a clone first runs its creator's program, which it lists as inherited.
* An inherited program is listed only when something is attributed to it.
* When the command cannot start, its process lists the program that kizz tried to start, without a status.

Everything the tree records belongs to the program that its process ran when the call was made.
A successful `exec` belongs to the program that it starts: that program's own path, its interpreters and its ELF loader.
A failed `exec` belongs to the program that made the call.
Connections, untraceable calls and unknown system calls belong to programs in the same way.

An observation is a path with its access kinds, and each kind with its outcomes.
An outcome is `ok`, the name of the error that a failed call returned, such as `ENOENT`, or `unknown`.
A call whose result the tracer never saw, because its thread was killed during the call, has the outcome `unknown`.
An error number without a name is written as `errno` and the number, such as `errno 200`.
The kinds of each path in the tree, combined over every program, are exactly that path's kinds in the combined accesses.
The tree lists every reason that the trace is incomplete, each with its program, while the combined result names the first.

### What is recorded

For each step, kizz records every path the command touched, combining the kinds of access for each path:

* read: content was read
* probe: existence or metadata was checked, including lookups that found nothing
* list: a directory's entries were read
* write: the path was created, modified, renamed, removed or had its metadata changed
* exec: the path was run as a program, or the kernel loaded it to run one, as a `#!` interpreter or an ELF loader
* xattr: the path's extended attributes were read or listed

The cache check keeps these combined kinds with each difference that it finds,
and the explanation stores them with each changed input,
so an explanation names [how the command used each changed path](#access-kinds-of-a-changed-input).

When the command finishes, kizz records the state of every touched path, concurrently.
The next cache check compares the current state with that recorded state, so a file a step writes and then reads,
or a temporary file it creates and removes, needs no special handling.

The final state can differ from what the command consumed: a command may rewrite a file after it read it,
or something else may change the file while the command runs.
So the tracer also notes the metadata of each regular file when the command first opens it for reading or runs it,
unless the command wrote that path earlier in the run, or the call that opened it created or truncated it.
For a file that it noted so, the tracer also notes, at the entry of the command's first call that writes that path,
whatever the tracer counts as a write of it
(an open for writing, a truncation, a rename onto it or a removal),
the file's metadata and content hash at that moment: its content before the write.
When the command finishes, a file whose state then differs from its first-read metadata is either a race or a self-written input,
as [Results that are not cached](#results-that-are-not-cached) says.
Directory listings are compared by their final state only.
The listing of the directory where kizz runs, both the recorded one and the one a check compares with it,
leaves out the entry of the preload file `.kizz.json`, which is [never a dependency](#never-a-dependency).
Since the decision of 2026-12-18, a file given as `stdin` is recorded as a read of the command, with its first-read state,
and the step record also stores the Unix sockets that the run refused, as an optional appended field.

### Path states

* Absent.
* Regular file that was read, including a program that was run: size, modification and change times in nanoseconds, inode, device,
  mode (its type and permission bits) and owner (user and group), plus a BLAKE3 hash of its content.
* Any other regular file, such as one that was only checked or only written: that the command touched it, and the same metadata.
  Kizz never hashes it.
* Directory: its mode, owner, and modification and change times.
  When listed, also a hash of its entry names and types in the order the file system returned them,
  plus the entries themselves when there are not too many
  (up to 1,000), so explanations can name what appeared or disappeared, or say that only the order changed.
  Entry inode numbers are not recorded.
* Symbolic link: the link target, plus the state of what it points to.
* A path whose extended attributes were read or listed also records them: their names and a hash of each value,
  for the path itself and, for a symbolic link, for what it points to.
* Device, FIFO or socket: type only.
* Anything under `/proc` or `/sys`: recorded so explanations and `kizz why` show the access,
  but never compared when kizz checks the cache unless the user tracks it, as described below.

### `/proc` and `/sys`

These are kernel interfaces, not files, and many of them change on every read.
Kizz records every access to them, so it is known that a command used them, but by default they never invalidate the cache.
The user decides which ones are meaningful: `run(..., track = [...])` lists `/proc` and `/sys` files,
using the same pattern forms as `ignore`, whose content then counts as an input of that step.
Kizz hashes a tracked file when it records the step and reads it again when it checks the cache, so a change re-runs the step.
Per-process paths such as `/proc/self` describe kizz when it checks the cache rather than the command,
so tracking them is rarely meaningful.
`track` patterns are part of the step's cache key.

### Machine state

The state of the machine, and the process state that a command inherits, can change what the command does.
Kizz never compares it by itself: it observes it when a command starts and records it with the step,
and `kizz why` shows the parts that a step names, and every part with `--verbose`.
`run(..., machine = [...])` names the parts that count as an input of the step:

* `kernel`: the kernel release and version
* `limits`: every resource limit, soft and hard
* `affinity`: the CPUs the command may run on
* `memory`: the total and the available memory
* `filesystem`: the type and mount flags of the file system that holds the working directory
* `disk`: the size and free space of that file system

A step runs again when a value of a part it names differs from the recorded one,
and the explanation names each changed value with its old and new value.
Available memory and free space change on almost every build, so a step that names `memory` or `disk` runs on almost every build.
The names are part of the step's cache key, and an unknown name fails the task.
The host name, the credentials, the umask, the machine architecture and the CPU model are not per step:
they are the [cache identity](#cache-identity).

### Behavior kizz cannot see

Kizz assumes a command does nothing it cannot observe: no dependence on time, randomness, the network, process IDs,
or anything else that is not a file access.
When the user knows a command breaks that assumption, for example because it may download something,
they mark it with `always = True`.
The command then runs on every build, and its dependencies are still recorded.
If it does not change anything another step depends on, the cost is time, not correctness: dependent steps compare content hashes,
find nothing changed, and stay cached.
This assumption is about commands.
Kizz's own network access, for remote modules and `fetch()`, is no such behavior: kizz performs it,
checks it and stores what it gets, as [Network assets](#network-assets) says.

Kizz detects connections to the network and to Unix sockets, because what comes back is an input it cannot see.
Since the decision of 2026-12-13, a command's IPv4 and IPv6 network access is governed by its `network` argument,
as [Network policy of commands](#network-policy-of-commands) says: by default it is denied,
and `network = True` allows it and only records it.
Unix socket connections are not governed: kizz warns once per step when it sees them,
naming the destinations supplied to the system calls.
An IP destination can appear even when a call fails or only selects a route, including when its supplied port is zero.
`network = True` acknowledges expected Unix socket activity and suppresses this warning; `network = False` and a list do not.
The option does not change the step key.
A result with Unix socket connections is still cached, and `kizz why` lists the step's connections.
Since the decision of 2026-12-18, Unix socket connections are governed by the step's `sockets` argument,
and the Unix socket warning above and the acknowledgment by `network = True` no longer exist:
a socket that `sockets` does not allow is refused softly and reported, and an allowed one is recorded and cached without a warning.
Wherever the warning is printed whole, under `--verbose` and in a build's summary when warnings are not held,
it is a [detail](#explaining-decisions): the command, the count of its targets and the rest of the reason, ended with `:`,
then each address or socket on its own line, indented by two spaces.
The warning for files changed by something else during a run has the same form: the reason with the count of files, ended with `:`,
then each file in backticks on its own line.
Kizz warns when the command runs, not on a later cache hit.
Kizz also assumes that a command has no effect outside the files it writes.
A cache hit does not repeat an upload, a database update or a notification,
so a command whose effect must happen on every build is marked `always` as well.
Devices, FIFOs and sockets are compared by type only, never by what they deliver or by the service behind them.

### User exceptions

The user, never kizz, decides what to leave out, except for the one exception below that kizz always makes.
`run(..., ignore = [...])` takes a list of patterns, and matching paths are not recorded for that step.
Kizz also omits matching children from directory listings when recording and checking a step.
A pattern is a path, a glob, or a regular expression prefixed with `re:`, matched against absolute paths.
Relative globs are anchored at the task directory, and a leading `~/` means the caller's home directory.
Starlark variables make reusable sets, such as `GO_CACHE = ["~/.cache/go-build/**"]`.
Ignore patterns are part of the step's cache key, and `kizz why` reports how many accesses each step ignored.
Kizz adds one exception of its own, which no pattern and no option turns on or off:
the preload file of the directory where kizz runs is [never a dependency](#never-a-dependency),
and its dropped accesses count with the ignored ones.
Kizz adds no other exception.

## Cache

### Location

* The cache is `KIZZ_CACHE_DIR` when set, otherwise `$XDG_CACHE_HOME/kizz`, otherwise `~/.cache/kizz`.
* One cache serves every build on the machine, wherever it starts.
* Cache keys use the absolute directory of each task, not the directory kizz was started in.
  Running `kizz build ci` deep in a tree and then again four directories up reuses the results already built below.
* Moving a project to a new path means building it again; keys that survive a move need output restoration,
  which is a later extension.
* The cache only grows during builds; `kizz cache` cleans it up and `kizz cache optimize` compacts it,
  as described in [Cleaning up the cache](#cleaning-up-the-cache).
* The cache directory holds the canonical database `db/`, the fetched content `fetch/`, the restorable outputs `outputs/`,
  the lock file `kizz.lock`, and, for [cache clones](#cache-clones), the directory `clones/` and the lock file `clones.lock`.

### Cache identity

The cache is not portable: it belongs to the machine and the user that created it.
When kizz creates the database, it stamps it with the host name, the credentials
(the effective user and group and the supplementary groups), the umask, the machine architecture and the CPU model.
Every later command that uses the cache compares the stamp with the current values.
If any of them differs, kizz refuses to use the cache, names each value that differs, and exits with status 2.
`kizz cache reset --all` still wipes such a cache, and the next build stamps the new one; another cache, set with `KIZZ_CACHE_DIR`,
avoids the conflict.
The kernel, resource limits, memory and the rest of the machine state are per step; see [Machine state](#machine-state).

### Database

The cache is a key-value store: SurrealKV, embedded, in the `db` directory of the cache, the canonical database.
Each `kizz build` and `kizz run` works on a [clone](#cache-clones) of it and merges its changes back.
Records are CBOR, encoded with `minicbor`; CBOR stores binary data such as hashes and captured output directly.
The store holds these records:

* step records, by step key: the full step specification for explanations, the observations with their recorded states,
  the exit status, the captured output, the duration, the step metadata below, and why it ran,
  with the access kinds of each changed input and the old and new values of each change, and the self-written inputs of the run,
  sorted by path, each with whether its content changed (yes, no, or not compared, for a race file)
* step positions: the step key each task used last time at each step position,
  so kizz can explain what changed when the key itself changed
* task records: the task program hash, a summary of the task's last run, and the fetches of that run, for explanations
* last writers: for each path, the step or the task program that wrote it most recently.
  The preload file of the directory where kizz runs has no entry, because it is [never a dependency](#never-a-dependency).
  A write to a device, a character or block device such as `/dev/tty`, `/dev/null` or `/dev/pts/0`, is no output.
  Kizz judges that by the file type the system reports for the path when it records the write, not by the path's name;
  a path that is gone by then is no device.
  The write stays an access in the step record, so the observation report and `kizz why` show it,
  but it never makes a last-writer entry, a learned-order edge, or a file change that gives the build another pass,
  and so `kizz cache reset` has nothing of it to count or remove.
* learned order: for each task and target expression, the tasks whose outputs it consumed.
  Named runs can learn an order separately from builds.
  No edge comes from the preload file of the directory where kizz runs, because it is [never a dependency](#never-a-dependency).
* source records, by canonical URL: what the fetch store holds for each source, as [The fetch store](#the-fetch-store) says
* destination records, by the absolute directory of a mirror that is not vendored: its source, the files it wrote with their hashes,
  and the directories it created
* a schema version, which rises whenever a record changes its form, as it did for the access kinds of changed inputs,
  the old and new values of their changes, and the self-written inputs of a run with whether their content changed,
  again for the interactive flag of a step key, and for the stamps of cache clones and the step metadata
* the cache identity: the stamp of the machine and user that the cache belongs to
* the generation, `meta/generation`: a UUIDv7 written when the database is created,
  so a new one after `kizz cache reset --all` differs from the old
* `meta/last-compacted`: when kizz last compacted the database (see [Cache clones](#cache-clones))
* the journal, `journal/<database key>`, only in a clone: for each key that the clone wrote or deleted,
  the stamp of its last change and whether it was a write or a delete
* delete markers, `deleted/<database key>`, and reset markers, `reset/<absolute path>`, each with a stamp:
  a key that `kizz cache clean`, a path reset or a merged delete removed, and a path that a path reset wiped

Every stored value outside `meta/` carries a stamp, a UUIDv7: the value is stored in an envelope,
a CBOR array of the stamp and the record, so the merge reads the stamp of any value without knowing its type.
The `meta/` keys are never merged.
Last writers, learned order, fetched sources, step positions, task records,
destination records and the markers each carry one stamp, of when they were written.
Stamps come from one generator that is strictly increasing within a process, by the counter method of RFC 9562.

Step records carry this step metadata:

| Field | Type | Set when |
| --- | --- | --- |
| `run_started` | ms timestamp | the step executes (the `run_finished` time minus the duration) |
| `run_finished` | UUIDv7 | the step executes, when it ends and its record is written |
| `last_hit` | UUIDv7 | a cache hit restores the step (re-stamp on hit) |
| `total_runs` | counter | +1 for each execution |
| `cumulative_run_time` | ms counter | + the execution's duration, measured with the monotonic clock, rounded up, at least 1 ms; a saturating `u64` |
| `total_hits` | counter | +1 for each hit |

* `run_started` replaces the time when the step ran.
  The duration stays, and `run_started` is derived from it.
  The time when kizz began writing the observations, before it read the state of any path, stays too,
  as the base of the two-second rule of the [cache check](#cache-check).
* A step record's stamp is the later of `run_finished` and `last_hit`.
  A cache hit therefore writes its step record, in the transaction that ends its task.
* The counters are metadata of the record: when a record wins the merge, its counters replace the other side's.
  There is no additive merge, and a slight undercount under contention is accepted.
* A record's owners belong to it: a record that loses the merge loses its owners too.

The database is shared by concurrent threads within a build; SurrealKV provides concurrent transactions.
The store's runtime runs SurrealKV's work on the threads that use the store and starts no thread of its own.
Kizz builds SurrealKV from a copy in `vendor/surrealkv`, patched so that it never panics when a thread cannot start.
The store opens SurrealKV with the patch's clock option, so SurrealKV starts no clock thread.
That clock reads the system clock directly on every reading, and each reading is greater than the one before.
SurrealKV's write pacing is turned off, with its write stalls, and the patched pacing starts no thread.
To replay several log segments, SurrealKV starts a thread when it can, and otherwise replays them on the calling thread.
`vendor/surrealkv/KIZZ-PATCHES.md` lists each change against SurrealKV 1.4.0, with its reason, to offer upstream.

### Fetched content

The records of the [fetch store](#the-fetch-store) are in the database, and its content is in files under `<cache>/fetch/`:

* `<cache>/fetch/content/<first 2 hexadecimal digits>/<other 62 hexadecimal digits>`: each content file,
  named by the BLAKE3 hash of its content.
* `<cache>/fetch/tmp/`: content being written.
  Kizz streams it into a temporary file there while it computes its BLAKE3 hash, SHA-256 hash and size,
  then renames the file into place, so a content file only ever appears complete.
  The directory is on the same file system, so the rename is atomic.
  An existing content file with the same hash is kept.
* `<cache>/fetch/git/<hexadecimal BLAKE3 hash of the canonical remote URL>.git`: the bare, partial repository of each git remote.
  It keeps one ref, `refs/kizz/<commit ID>`, for each commit that kizz fetched into it, so that git keeps the commit's objects.
  The refs accumulate: `kizz cache clean` and a path reset keep the repositories, and only `kizz cache reset --all` removes them,
  with the rest of `<cache>/fetch/`.

Live runs share `fetch/`: each run builds against its own [clone](#cache-clones) of the database,
but the content files are written to a temporary file and renamed into place by content hash, which is safe concurrently.
Two runs can fetch into the same git repository at once; git's own locking guards it,
and a fetch that fails because of it follows the [failure policy](#failure-policy).

Restorable outputs are files under `<cache>/outputs/`, named by content hash,
which a step record's outputs name and a cache hit restores from.
They follow the same rule: written through a temporary file and a rename, and shared by live runs.

### Lock file

* The cache directory holds `kizz.lock`.
  A process holds an exclusive lock on it (`flock`) only for short work on the canonical database:
  a build or a run holds it to recover crashed clones and to clone the database, and again to merge back,
  as [Cache clones](#cache-clones) says; these holds take milliseconds.
  No build or run holds it while its tasks run, so parallel builds do not wait for each other's whole run.
* A cache command holds it for its whole work, and `kizz why` while it reads the canonical database.
* The first process to ask for it wins, and any other waits for that short hold.
* The holder writes its details into the file: process ID, user, host, working directory, command line and start time.
* A waiting process prints those details at once, and prints them again if a different process takes the lock while it waits.
  The notice applies to the short holds of builds and runs and to the cache commands.
* The kernel releases the lock when the holding process exits for any reason, including a crash or `SIGKILL`,
  so a dead build never blocks another.
* On a normal or interrupted exit, kizz also deletes the file, and a file left behind by a crash is taken over by the next build.
  It also deletes the file when a thread overflows its stack, as [Kizz never panics](#kizz-never-panics) says.
* After taking the lock, a process checks that the file it locked is still the file at that path, and retries if not.
  This closes the race between one process deleting the file and another locking it.
* The cache directory also holds `clones.lock`, which is never deleted and so needs no inode check.
  Each running clone holds a shared lock on it; `kizz cache clean` and `kizz cache reset` take it exclusively.
* The lock order: every process takes `clones.lock` before `kizz.lock`, and never the other way round.
  A build or a run takes `clones.lock` shared, then `kizz.lock`;
  it releases `kizz.lock` after cloning and keeps `clones.lock` until its merge is done.
  `kizz cache clean` and `kizz cache reset` take `clones.lock` exclusively, then `kizz.lock`.
  Any other order would deadlock a finishing run, which needs `kizz.lock` to merge, against a waiting `clean`.
* Two builds in the same worktree at the same time are not made safe by clones: they overwrite each other's files.
  Builds that must not share a cache can still use separate caches through `KIZZ_CACHE_DIR`.

### Cache clones

Each `kizz build` and `kizz run` builds against a private clone of the canonical database and merges its changes back when it ends,
so parallel runs on one cache neither wait for each other's whole run nor start from an empty cache.

The flow of every `kizz build` and `kizz run`:

1. Take `clones.lock` shared, then `kizz.lock`, as [Lock file](#lock-file) says.
2. Recover: merge, then delete, every clone under `<cache>/clones/` that no process holds a lock on, because its owner crashed;
   print a notice for each clone that was dropped or left.
3. Clone `db/` into `<cache>/clones/<uuid>/`, a sibling of `db/` and never inside it:
   SurrealKV deletes unknown table files in its own directory, and the cache commands treat `db/` as a unit.
   The canonical database is closed and nobody writes it while `kizz.lock` is held, so a file-by-file copy is consistent.
4. Take an exclusive `flock` on the clone's directory, then release `kizz.lock`.
5. Build against the clone.
   The store takes the database directory separately from the cache root: the clone's database is private,
   and `fetch/` and `outputs/` stay shared at the cache root, as [Fetched content](#fetched-content) says.
6. Every commit syncs, and writes the keys it wrote or deleted into the journal in the same commit,
   so a crashed clone still knows what it changed.
7. At the end, on a normal exit and after a handled Ctrl-C, close the clone's database, take `kizz.lock` again and merge.
   Only the handled interrupt merges: `SIGTERM`,
   `SIGKILL` and a stack overflow end the process and leave a clone that the next lock holder recovers.
8. Apply the journal, close and so sync the canonical database, and only then delete the clone.
9. Check whether to compact, still under `kizz.lock`.
10. Release `kizz.lock`, then `clones.lock`.

The clone method:

* Reflink each file (`FICLONE`) where the file system supports it.
* Otherwise hard-link the table files, `sstables/*.sst`, which are immutable once written, as SurrealKV's own checkpoint does,
  and copy the log (`wal/`), the manifest and the value log, which are appended or replaced in place and are never hard-linked.
  A file whose hard link is refused is copied.
* SurrealKV's `LOCK` file only holds a process ID; copying it is harmless.

The layout of a clone:

* `<cache>/clones/<uuid>/`, where `<uuid>` is a UUIDv7 in its usual text form, holds `db/`, the copy of the database, `holder`,
  the run's lock details for waiting notices, and `merge-attempts`.
* The `flock` of the run is on the directory `<cache>/clones/<uuid>/` itself.
* A clone is built as `<cache>/clones/<uuid>.tmp/` and renamed when the copy is complete;
  recovery deletes a `.tmp` directory unread.

The merge, for each key in the journal:

* The value with the newest stamp wins, and its metadata goes with it.
  The canonical side's stamp is the newest of its value's stamp and of the markers that apply to the key.
* A reset marker or a delete marker counts as a stamp: a record under a path that was reset after the clone was taken is dropped,
  and a winning delete removes the canonical value and leaves a delete marker.
* The comparison of a step key is the later of `run_finished` and `last_hit`; the larger wins,
  and ties are broken by UUIDv7 byte order, the random bits.
* Identical values are skipped, as an optimization only.
* Records are never spliced: a step record wins or loses whole.
* The merge is idempotent: applying a journal again gives the same result, wherever an earlier attempt stopped.
* Markers are removed during a compaction check when `<cache>/clones/` holds no clone at all,
  because then no older value can arrive.

Failed merges:

* A permanent failure, because the schema version, the identity or the generation differs
  (a `kizz cache reset --all` happened since the clone was taken), deletes the clone and prints a notice.
* A failure that may be temporary, such as an I/O error or a full disk, leaves the clone for the next lock holder to recover.
  The process about to merge a clone, its owner or a recoverer, first increments its `merge-attempts`;
  a clone whose count is already 3 is deleted with a notice.
  A clone that cannot be opened at all counts as a temporary failure.
* The run prints, for example, `this run's results were not merged into the cache yet: <reason>`.
  The build's exit status is the build's own; a merge failure does not change it.

Recovery and pruning of clones that crashed runs left, the clones nobody holds a lock on:

| Command | What it does with them |
| --- | --- |
| `kizz build`, `kizz run` | merged, then deleted |
| `kizz cache optimize` | merged, then deleted, then a full compaction |
| `kizz cache clean` | deleted unread |
| `kizz cache reset` | deleted unread |

A live clone is never touched.

The compaction check, after the merge and still under `kizz.lock`:

* Compact when the top-level (L0) table count exceeds a hard-coded `COMPACT_TABLE_LIMIT` of 8,
  or when more than a hard-coded `COMPACT_INTERVAL` of 6 hours has passed since `meta/last-compacted`.
  A missing stamp is overdue, and a stamp in the future is due; the arithmetic is checked, because kizz never panics.
* `meta/last-compacted` is written before compacting, with the memtable flushed, so its own write is compacted in.
  The compaction is SurrealKV's `Tree::compact_range` over the whole key range.
* Kizz does not compact at every merge: step keys are BLAKE3 hashes, so any compaction rewrites nearly the whole database,
  and live clones keep old tables alive.

Correctness:

* Different worktrees and projects never collide: step keys include the absolute working directory,
  and the path-keyed records use absolute paths.
* In the same worktree the newest stamp wins.
  A wrong pick only causes a cache miss, because a step record is reused only when every recorded input matches the disk,
  and its outputs come from that one real run.
* A restore from a record whose output file `kizz cache clean` removed is a miss, not an error.
* Two concurrent builds in the same worktree are not made safe by this, because they overwrite each other's files;
  that is out of scope.
* `kizz why` reads the canonical database only, so a run's results are visible after its merge.

With `KIZZ_CACHE_TIMINGS=1`, `kizz build` and `kizz run` print one line on standard error for the clone
(its method, files and time)
and one for the merge (journal entries, applied, skipped and dropped ones, its time, the L0 and total table counts after it,
and whether it compacted and how long that took), so the cost of clones can be measured on a busy cache.

### Step keys

A step's key is a BLAKE3 hash, derived with a versioned context string, of a CBOR encoding of these values written with `minicbor`:

* the task program hash, covering the block and every loaded module
* the absolute working directory
* the arguments
* the environment passed to the process
* the `stdin` content; since the decision of 2026-12-18 its kind: text as before, bytes as a CBOR byte string,
  and a file as its kind and path, never its content, which is a recorded input instead
* the capture mode
* the ignore patterns
* the `track` patterns
* whether `timestamps` is set
* the `machine` names
* whether `untraced` is set
* whether `interactive` is set
* the occurrence number, which counts identical commands earlier in the same task run,
  so a command repeated in a task gets one cache entry per repetition

The encoding is deterministic: definite lengths, fields in a fixed order and maps sorted by key,
so the same step always produces the same key.

`always`, `stream`, `expect` and `network` are not in the key, because they change what kizz does with a step,
not what the command does.
The `network` list, the addresses that kizz resolved for it and the DNS servers are not in the key either, and are never stored,
as decided on 2026-12-13, so changing them never invalidates a cached step.
`sockets` and `inline_shell_reason`, decided on 2026-12-18, are not in the key either, and the reason is stored only for display.
`timestamps` is in the key, because a record made without it keeps the timestamps of its latest cache hit.
`interactive` is in the key, so that the key of a marked command differs from the key of the same command unmarked.
No record of an interactive task is ever reused, because each of its commands is untraced, so the flag guards no replay;
it stays because removing it would cost another round of new keys for no gain.
Adding the flag raised the version of the context string, so every step got a new key once.

### Cache check

1. Look up the step key.
   With no record, the step has never run with this exact specification, so it runs.
2. With a record, compare every recorded observation with the current file system, concurrently.
   If everything matches, the step is a cache hit.
   If anything differs, the step runs, and the explanation lists every difference.
3. A hit whose restore needs an output file that is gone from `<cache>/outputs/` is a miss: the step runs, and it is no error.

A regular file that was read is compared like this:

* Different type, permission bits or owner: changed, without hashing.
  A command may check them, so the same content does not make them unchanged.
* Different size: changed, without hashing.
* Same size and same metadata (modification and change times, inode, device, mode and owner): unchanged.
* Same size, mode and owner, but different times, inode or device: maybe changed, so kizz hashes the file.
  If the hashes match, the file is unchanged, and kizz stores the new metadata so the next check takes the fast path.
* If the recorded modification time is within two seconds of when the record was written, metadata cannot prove the file unchanged,
  so kizz hashes it, as git does for racily clean files.

A regular file that was neither read nor run has no hash, so its metadata is the whole dependency:
any difference in size or metadata is a change, and the check gives one change that holds the old and new metadata,
so the explanation names every field that differs, old and new, in this order: size, modification time, change time, inode, device,
permission bits and owner.
A tracked `/proc` or `/sys` file keeps the first difference only.
A file that was read or run gives one change, the first in the order of comparison above, with timestamps under `timestamps`,
then its content, because its metadata only decides whether to hash it.
A directory also gives one change: its permission bits, then its owner, then its times under `timestamps`, then its listing.
A path whose type changed names what was and what is there, each one of `file`, `directory`, `symlink`, `block device`,
`character device`, `fifo`, `socket`, `other` or `unreadable`; where the check cannot name both, as when a listing or a hash fails,
the change says only that the type changed.
A directory's mode and owner are always compared.
A listed directory is listed again and compared by its entries, in the order the file system returns them.
A path whose extended attributes were recorded is compared by them too: an attribute that appeared,
disappeared or changed is a change.
Untracked paths under `/proc` and `/sys` are never compared.

Programs cannot set the change time, so a tool that restores modification times
(`tar`, `rsync -t` or `cp -p`) still trips the metadata check.

With `run(..., timestamps = True)`, the bytes do not decide alone.
A different modification or change time of a file or directory that the step read, ran, listed or checked is a change,
found without hashing.
A new or removed hard link changes a file's change time, so it also runs such a step again.
Access times are never compared, because reading a file changes them.
Neither are the times of a symbolic link itself.

During a build, file states and hashes are held in a concurrent in-memory cache,
so a file that many steps depend on is hashed once per build.
An entry is dropped when a step records a write to its path.
Hashing uses BLAKE3, multi-threaded for large files.
Hashing and the other parallel work of a command run on kizz's worker pool, as [Kizz never panics](#kizz-never-panics) says.

### Results that are not cached

* Commands killed by a signal, including interrupted commands.
* Runs that the tracer reports as incompletely traced.
* Runs that made a system call that the tracer does not know, unless `kizz build --cache-unknown-syscalls` is given.
* Runs in which something other than the command changed a file after the command first read it or ran it: a race.
  A file that the command read or ran is such a race when the command never wrote it,
  or when its metadata before the command's first write of it differs from its first-read metadata,
  because then something else changed it between the read and the write.
  The explanation names each such file as `changed by something else while the command ran`.
* Commands that could not start for a reason other than a missing or non-executable program.

These run again on the next build, with that stated as the reason.
A run in which something other than the command changed a file it read gets a loud warning.
Within a build, kizz keeps the paths such a command touched in memory, so a later pass reruns it only if one of them changed.
A tracer failure counts as a command that ran, and it leaves no record.
Within a build, kizz keeps such a failure in memory too, so no later pass runs that command again.

A self-written input is a regular file that the command read or ran, and then wrote, in the same run, and that is no race.
It does not make the result uncacheable: self-modification is not a problem.
A file that the command writes before it ever reads it has no first read, and is recorded like any other path.
Kizz decides whether a self-written input changed by its content alone, never by an open for writing or a touched timestamp:
its content changed unless the hash noted before the command's first write of it equals the hash recorded after the run,
and it changed also when either hash is missing, because the file could not be hashed or is gone or no regular file after the run.
A changed timestamp, inode, permission bits or owner alone is the same content.

* When every self-written input of a run has the same content, by a rewrite or by an open for writing alone, nothing changed:
  the run gets an ordinary record with the states after the run, it is a cache hit from then on, and no pass follows because of it.
* When at least one has changed content and no file is a race, the step's result is what its exit says,
  and the record holds the states after the run, the new state, and lists the rewritten files.
  It is not a cache hit at its next check: the step runs once more when a pass next reaches it, in the next pass of this build or,
  if the build stops before that, in the next build, and that run's record replaces it.
  The reason of that run is that inputs changed, with one input for each such file: its content changed, this step last wrote it,
  and it is self-inflicted because this command writes it and also reads it.
  Such a result is not uncacheable: it has no `uncacheable` status and gets no loud warning.
* A run with a race file is uncacheable, whatever it rewrote itself, and its explanation lists every file.

A result that stays uncacheable keeps the rule above: kizz keeps it in memory,
and a later pass reruns it only if a path it touched changed.

A command whose program is missing or not executable fails its task and is recorded like any other failure,
with every path kizz checked while looking for the program.
It runs again once the program appears, for example after another task builds it.

### Commands that always run

An `always` command runs at most once per build, when a pass first reaches it, and is recorded like any other step.
That is normally the first pass; later passes of the same build reuse its result without running the command again.
A command first reached in a later pass, or with a new step key, therefore runs once in that pass.
If it rewrites files with identical content, dependent steps see unchanged hashes and stay cached.
If it changes content, dependent steps run again, as they should.
Every command of a task marked `cache=never` runs as if it were marked `always`, and its reason names the task option.
Nothing makes such a command cached.
Every command of an [interactive task](#interactive-tasks), marked `interactive = True` or not, runs every time it is reached,
also within one run, and is recorded as an untraced command that always runs is recorded, with no observed accesses,
and with the reason that its task is interactive, so it is untraced and runs every time.
Nothing makes it cached: no cache check is made for it, no record is reused, and `--no-cache` changes nothing for it.
`kizz run --no-cache` runs every command of its task, also one that a cache hit would replay, and its reason says so.

### Cleaning up the cache

The shared cache only grows during builds.
These commands clean it up.
They change cache entries only, never project files, with one exception:
`kizz cache reset --remove-mirrors` deletes the files of the mirrors whose records it removes.

* `kizz cache clean` removes entries about files and dependencies that existed when kizz recorded them but no longer exist.
  It scans every recorded path concurrently.
  A step record that depends on such a file is removed as a whole,
  because dropping a single dependency from a record would let the record match when it should not.
  Turning the dependency into a missing-file dependency would be wrong as well,
  because the recorded result was produced while the file existed:
  a step that read the file would replay output its command can no longer produce,
  and a step whose output file was deleted would never run again.
  Task records, step positions and learned order for `kizz.md` files that no longer exist are removed too,
  as are last-writer entries for paths that no longer exist; a write to a device makes none ([Database](#database)).
  Dependencies on files that did not exist when they were recorded are kept, because they are still valid.
  It asks for no confirmation, because it removes only entries for files that are gone; the worst case is a rebuild.
* `kizz cache clean` also cleans the [fetched content](#fetched-content): it removes content files that no source record references,
  temporary files left in `<cache>/fetch/tmp/`, and destination records whose directory no longer exists.
  It keeps source records and their content, which builds share by URL, and the git repositories.
* `kizz cache reset --all` wipes the whole cache, the fetch store and `<cache>/fetch/` included,
  also one that kizz refuses to use because of its identity.
* `kizz cache reset [path]` wipes every entry for tasks under the path, which defaults to the current directory: their step records,
  step positions, task records and learned order, the last-writer entries for paths under it,
  and the destination records of mirrors under it.
  It keeps source records and content, which are shared by URL and belong to no path.
* Both resets show what they will remove, such as the number of tasks and records, and ask for confirmation first.
  `--yes` skips the question, and without a terminal a reset refuses to run unless `--yes` is given.
* `kizz cache clean` and `kizz cache reset` take `clones.lock` exclusively, then `kizz.lock`, as [Lock file](#lock-file) says,
  so they run only when no clone is live; while they wait for live clones, the waiting notice names the clones' holders.
  Because `flock` gives a waiting exclusive locker no priority, they can wait as long as new runs keep starting.
  A reset asks its question while it holds both locks.
* Both delete every orphaned clone unread before they read the database, and say how many when any.
* `kizz cache clean` and a path reset write a delete marker for every key they remove,
  and a path reset also writes the reset marker of its path; since no clone is live, they then remove the markers.
  Both end with a full compaction and set `meta/last-compacted`.
  `kizz cache reset --all` also removes `<cache>/clones/`, and the next database has a new generation.
* `kizz cache optimize` takes `kizz.lock`, waiting with the notice like every cache command, and not `clones.lock`:
  compacting the canonical database is safe while clones are live, because they hold their own links.
  It merges and deletes the orphaned clones, writes `meta/last-compacted`, and compacts the whole database down to the last level,
  with the memtable flushed, which frees the space of deletions.
  It reports, for example, `cache optimized: 4 tables → 1, 16.1 MB → 15.8 MB, 0.21s`.
  It removes the markers only when no clone exists.
  An empty or missing cache prints that there is nothing to optimize and exits with status 0.
* A waiting cache command says what it is waiting for, as a waiting build does.

A reset that removes destination records would leave the files of those mirrors without a record.
"If they cache-reset which would leave dangling mirrored files they should opt in and say yes leave dangling mirrored files":

* `--remove-mirrors` also deletes the files of the mirrors whose destination records the reset removes.
  It deletes only recorded files, and the directories that the fetch created that end up empty; stray files stay.
  Recorded files that were edited locally are deleted too, and listed separately as "changed since fetched".
  Files are deleted first, then the records, so a deletion that fails stops the reset with status 2, removes no record,
  and kizz says what it already deleted and what remains.
  A recorded path that breaks the path rules of [Mirroring a tree](#mirroring-a-tree)
  (not valid UTF-8, absolute, a `.` or `..` component, an empty segment, a NUL, a newline or a backslash)
  is never deleted: `--remove-mirrors` refuses such a record with status 2 before anything is deleted or removed, naming the paths.
  A path below a symbolic link or anything else that is not a real directory is never deleted either.
* `--keep-mirrors` leaves those files in place, untracked.
  The next build treats them by the "No record" column of [Mirroring a tree](#mirroring-a-tree).
* With a terminal and neither option, the confirmation lists the mirrors and asks explicitly whether to leave them untracked.
  "No" aborts the whole reset, and nothing is removed.
* Without a terminal, or with `--yes`, exactly one of the two options is required when mirrors would be left,
  and otherwise kizz exits with status 2 and names both options.
  "`--yes` is opt in no prompting, you get what you asked for": `--yes --remove-mirrors` deletes without a question.
* Both options together are a usage error, and either option with no affected mirror changes nothing.
* Vendored directories and single-file fetches have no destination record, so a reset never touches their files.
* The same rules apply to `kizz cache reset --all`, which removes every destination record.
* A cache that kizz cannot read as its own, because its identity or its schema version differs, needs no mirror option to be wiped,
  and `--remove-mirrors` is refused for it, because its paths describe another machine.

## Network assets

Kizz reads two kinds of asset over the network itself: Starlark modules, through a remote `load()`, and files or trees of files,
through `fetch()`.
Since the decision of 2026-12-13, the network access of commands is governed by the
[network policy of commands](#network-policy-of-commands); these assets are explicit inputs that a task program names by URL.
Kizz fetches them, stores them in its cache, checks them upstream as the program asks, and validates what it gets.
`--offline` stops those checks, and it neither blocks nor allows the network access of commands, which only `network` governs.

### Sources and URLs

A source is named by a URL in one of these forms:

| Form | Meaning |
| --- | --- |
| `https://host/path/file`, `http://host/path/file` | One file, whatever the path ends with. The URL, query included, is sent verbatim. |
| `github://owner/repo//path/in/repo?ref=<ref>` | One file, through the GitHub REST API. Single files only. |
| `git+https://host/any/depth/repo.git//path/in/repo?ref=<ref>` | Git over https, using the `git` binary. |
| `git://...` | An alias of `git+https://...`. It is not git's legacy unauthenticated protocol. |
| `git+ssh://git@host/org/repo.git//path?ref=<ref>` | Git over ssh. |
| `git+file:///abs/path/repo.git//path?ref=<ref>` | Git from a local repository, for hermetic tests and local mirrors. |
| `s3://bucket/key` | One object. |
| `s3://bucket/prefix/` | Every object under the prefix: a tree. |

* `//` separates the repository from the path inside it, because repository URLs have any depth and branch names contain `/`.
* `?ref=` names a branch, a tag or a full commit ID.
  `github` and `git+` URLs require it, because there is no implicit default branch.
  A short name resolves as git resolves it: tags first, then branches.
  A full `refs/...` name is accepted.
* On `github` and `git+` URLs, `ref` is the only query parameter, and any other is an error that names it.
* An `https` or `http` URL sends its query verbatim.
* An `s3` URL takes no query: its key is the percent-decoded path, and a `?` in it is an error that says to percent-encode it.
* A `git+` or `s3` source whose path ends in `/` is a tree; the rule is for `git+` and `s3` URLs only.
  `git+https://host/org/repo.git//?ref=main` is the whole repository.
  Any other `git+` or `s3` source is a single file.
* An `https` or `http` URL is always exactly one file, whatever its path ends with.
  `https://host/download/latest/` names one resource, and kizz fetches it as one file.
  A trailing `/` is part of the path, and it is sent as written.
* A tree URL on `github` is an error that points at `git+https://github.com/owner/repo.git//path/`.
* Asking for a file where upstream has a tree, or for a tree where upstream has a file,
  is an error that says to add or remove the trailing `/`.
* A source is immutable when its `ref` is a full commit ID, of 40 or 64 hexadecimal digits, or when a `fetch()` gives its `sha256`.
  Once stored, an immutable source is never checked again.
  Every other source is mutable, tags included.
* The canonical URL is the URL without its fragment,
  with the scheme and the host lower-cased and `git://` rewritten to `git+https://`.
  The path, the query and the `ref` keep their case.
  It is the source's identity in the cache.
* Credentials are never part of an identity.
  For `git+ssh` the user name is part of the address, not a credential:
  `git+ssh://git@host/org/repo.git` and `git+ssh://host/org/repo.git` log in as different users and are different sources.
  So the canonical URL of a `git+ssh` source keeps the user name and never holds a password.
  For every other scheme (`https`, `http`, `git+https`, `git`, `git+file`, `github` and `s3`),
  the canonical URL holds no userinfo at all, neither user name nor password, because either can be a token.
  The fetcher still connects with the URL as written, userinfo included.
  Wherever kizz prints a URL or stores one for display, a password is redacted,
  and for the schemes other than `git+ssh` the whole userinfo is redacted.
* The fragment, after `#`, is never sent anywhere and is never part of the canonical URL.
  It carries options for `load()` only, as [Fragment options](#fragment-options) says.

### The fetch store

What kizz fetches is cached like everything else: "Fetch and load cache in the cache like everything else.
That way if multiple runs pull the same file, it's pulled once and reused everywhere, as long as it's the exact same URL/tag/etc.
If it changes, it changes once and then is used everywhere."

* The fetch store is part of the cache: the same directory, the same lock file and the same cache identity as every other record.
  So it cannot be seeded from another machine, and `--offline` works only where the content was fetched before.
* A source record, keyed by the canonical URL, holds the source's kind, file or tree, its validator,
  its resolved revision for display, the wall-clock time of its last successful check, and its content.
  For a file, the content is its BLAKE3 hash, SHA-256 hash, size and executable bit.
  For a tree, it is the list of entries, each with its relative path, upstream ID, optional size, executable bit and kind
  (file, symbolic link or submodule), and the hashes of the entries whose content is stored.
  An entry's size is known when the upstream listing gives it, as an S3 listing does, or once its content is stored;
  a git listing gives none.
  Only a file's content is stored; the other kinds are kept so that a mirror can name them.
  There is one source record per URL, with the latest content only and no history.
* A validator is what a fetcher's cheap check compares: an ETag, a Last-Modified time, a commit ID, a blob or tree ID,
  or an S3 ETag or listing digest.
* A destination record, keyed by the absolute directory of a mirror that is not vendored, holds the source URL,
  the files that the fetch wrote with their hashes, and the directories it created.
* A single-file `fetch()` has no destination record: its file is restored and compared through the source record's hashes.
* Content files are named by their BLAKE3 hash and written through a temporary file;
  [Fetched content](#fetched-content) gives the layout.
* Each kizz process also keeps a memo in memory only: the outcome of each source's check in that process.

### When a source is checked

* By default, once per build.
  The first use of a mutable source in a kizz process checks upstream, and every later use in that process,
  by other tasks or in later passes, reuses the result.
  This is also a correctness rule: one build sees one snapshot of each source.
* Every file taken from one repository and `ref` in a build comes from the same commit.
  For `git+` and `github` sources, the memo also keeps the commit that each repository and `ref` resolved to in the build.
  Once any source of that repository and `ref` is checked,
  every later use of any of its sources in the build is brought to that commit.
  A source that was fresh by `ttl` and served from the store earlier in the build is updated at its next use, which counts as work,
  so the passes converge.
* `ttl` is an integer of 0 or more seconds, by default 0.
  With a `ttl` above 0, a source whose last successful check is at most that many seconds old is not checked,
  and the stored content is used.
  A check that answers "unchanged" is successful and renews the time.
  A recorded time in the future counts as expired.
* `ttl` is an argument in the script only, of a `fetch()` call or in a `load()` fragment.
  Kizz has no TTL option and no TTL environment variable of its own.
* When two uses of one source in a build have different `ttl` values, the stricter one triggers the check,
  and the checked result then holds for the rest of the build.
* An immutable source that the store holds is never checked.
* `--offline` ignores `ttl` and never checks, as [Working offline](#working-offline) says.

### Failure policy

`on_failure` is `"fail"`, the default, `"warn"` or `"reuse"`: "their build, their policy".

* It applies only when the store holds a copy and upstream gave no answer: a connection, name resolution, TLS or timeout error,
  an HTTP 5xx or 429 status, a rate-limit refusal, or a git transport failure.
* `"warn"` uses the stored copy with a warning, which is held and printed among the [warnings](#warnings) of the build.
  `"reuse"` uses the stored copy with nothing on the terminal.
  Kizz records both, and `kizz why` shows them.
* A failed check is remembered for the rest of the build, and is not retried in every pass.
* A definite answer fails the task whatever the policy: not found, gone, access denied other than a rate limit,
  a `ref` that does not exist, or a path that is not in the tree.
* With no stored copy, every failure fails the task.
* A failed fetch fails only its task, and the other tasks still run.
* An interrupted fetch stores nothing partial, and it is not remembered as a failed check.

### Remote modules

```starlark
load(
    "github://owner/build-lib//rust/common.star?ref=v3#ttl=${LIB_TTL:-0}&on_failure=${LIB_ON_FAILURE:-fail}",
    "cargo_ignores",
)
```

* A `load` target that starts with a scheme, matching `^[a-z][a-z0-9+.-]*://`, is a remote module.
  Any other target is a local path, exactly as before, so a local name such as `lib#1.star` is never parsed for a fragment.
* Load targets are string literals that kizz collects before the program runs,
  so remote modules are resolved before any statement of the program runs.
* A module is identified by its local absolute path or by its canonical URL.
* A tree URL in `load` is an error, because a module is one file.
  An `https` or `http` URL is always one module file, whatever its path ends with.
* A remote module is fetched through the fetch store,
  with the rules of [When a source is checked](#when-a-source-is-checked) and [Failure policy](#failure-policy).
  Offline, it comes from the store, or the task fails.
* A remote module contributes its canonical URL, without the fragment, and its source to the task program hash,
  as a local module contributes its path and source.
  A changed remote module therefore gives the task's steps new keys.
  A literal fragment is part of the block's text, so editing it runs the task again like any edit of the block,
  while an option changed through a variable runs nothing again.
* Relative loads inside a remote module resolve against that module's own location.
  For `git+` and `github` sources, they stay in the same repository at the same resolved commit,
  and leaving the repository's root is an error.
  For `https`, `http` and `s3` sources, they resolve against the URL path.
  They inherit the parent's `ttl` and `on_failure`.
* A remote module may load relative paths and full URLs only; a local absolute path there is an error.
* Errors and Starlark tracebacks in a remote module name its canonical URL and its resolved revision.
* When a remote module's content differs from what the previous build used, kizz warns once per build,
  naming the URL and the old and new revision, among the [warnings](#warnings) of the build.
  The reason "the task program changed" names the module.

### Fragment options

"load fragments don't impact the cache, they are runtime options, like `--offline` is;
changing the URL outside the fragment affects the cache."

* The fragment of a remote `load()` URL is a list of `name=value` pairs separated by `&`.
  Its options are `ttl` and `on_failure`, with the meanings and built-in defaults above: 0 and `"fail"`.
* An unknown option, a repeated option or a malformed fragment, such as a pair without `=` or a `#` with nothing after it,
  fails the task and says what is expected.
  A bad value fails the task and names the option, the value, where it came from, the literal text or the variable's name,
  and what is accepted.
* `${VAR}` and `${VAR:-default}` are expanded, with the shell's meaning of `:-`:
  the default replaces a variable that is unset or empty.
  Only the braced form is expanded, and a `$` that `{` does not follow is literal text.
  A `${` without a closing `}`, with a name that is not letters, digits and `_` starting with a letter or `_`,
  or with any operator other than `:-` makes the fragment malformed.
  The fragment is split into options before expansion, so an expanded value never adds an option,
  and a default holds neither `}` nor `&`.
* Values come from the caller environment only, "like any other env var kizz recognizes": never from `.env` files,
  and never from the task environment.
* A variable that is unset or empty, without a `:-default`, gives its option the built-in default,
  exactly as if the option were not given.
  Kizz warns about it, once per build for each load site, because it may be a mistake.
* Expansion exists only in the URL fragment of a `load` statement.
  Outside the fragment, `${` is literal text and part of the canonical URL.
  It does not work in functions, in task code or in `fetch()`, where the environment functions, such as `env.caller()`, give values.
* A fragment on a `fetch()` URL is an error that points at its keyword arguments `ttl` and `on_failure`.

### Fetching a file

```starlark
got = fetch(url, to, ttl=0, on_failure="fail", sha256=None, headers=None)
```

* `fetch()` is a global that works in a task and while a module loads, as `fs` does: "For fetch it should be told where to store it.
  The cache then can track that as an output.
  This doesn't need any strace."
  A file that it writes while a module loads belongs to the loading task.
  Called with no task and no loading module, it is an error, as `run()` is outside a task.
* `env.caller()` needs a running task, so a `fetch()` at the top level of a module cannot take its `ttl` or `headers` from it.
* `to` is relative to the task directory unless it is absolute.
* A `to` that ends in `/` is a directory, and the file keeps its name: the last segment of the URL's path as written,
  percent-decoded, or for `git+`, `github` and `s3` sources the last segment of the path in the repository or of the key.
  It is never a redirect's target or a name that the server supplies.
  A URL with no usable last segment is an error that asks for a file name.
  For `https` and `http`, that is an empty path or a path that ends in `/`, and such a URL works with a `to` that names the file.
* A `to` that does not end in `/` is the file's path, so the file can take another name.
  If that path is an existing directory, the task fails.
* The write goes through the machinery of `fs.write`.
  It happens only when the content differs, so timestamps are kept and dependent steps stay cached.
  It creates parent directories and records a write access, the task becomes the file's last writer,
  and a changed file counts as work in the pass.
* A deleted or locally changed destination is restored from the store, without a network check when no check is due.
* Large files are copied from the store without loading them into memory, and the file gets the source's executable bit.
* `sha256="<64 hexadecimal digits>"`, for single files only, is the hash that the content must have, or the task fails.
  A mismatch names both hashes and leaves the destination untouched, and a malformed value fails before any request.
  With it, the source is immutable.
* `headers={name: value}`, for `https` and `http` only, adds request headers,
  such as an authorization header read with `env.caller()`.
  Header values are never stored, never printed and never part of an identity.
  `headers` on another scheme is an error.
* Two `fetch()` calls in one build that write the same destination file from different sources are an error that names both,
  so a build cannot flip a file between two sources in every pass.
  The same source fetched to the same file twice is fine.
* `fetch()` is not a step: it has no step key and is not traced.
  Its results reach commands through the files that it writes and through what the program does with its result.

`fetch()` returns a `fetch_result`:

* `path`: the destination
* `files`: the sorted relative paths of the files that the destination holds; for a single file, a list of its name
* `changed`: whether this call created, changed or removed a destination file
* `revision`: the commit ID for git and GitHub sources, the ETag for `https`, `http` and `s3` sources, or `None`
* `checked`: whether upstream was checked in this build
* `stale`: whether a stored or on-disk copy was used after a failed check, or unverified offline

### Mirroring a tree

```starlark
fetch(
    "git+https://host/org/arch.git//docs/?ref=main",
    "vendor/arch-docs/",
    match=["**/*.md", "**/*.svg"],
    ttl=int(env.caller("DOCS_TTL", "0")),
)
```

"The only place a set of files works is s3 or git, where you could say get the whole tree under this path, and put it HERE."

* The destination of a tree is a directory, with or without a trailing `/`.
  A missing directory is created, and a `to` that exists as a file fails the task.
* `match` is a list of patterns of the forms that `ignore` takes: a literal path, a glob, or a regular expression after `re:`.
  They are anchored at the root of the fetched tree and matched against each entry's relative path,
  which is also what a `re:` pattern sees.
  `*` and `?` stay within one path component, and `**` crosses components.
  A pattern that is absolute or starts with `~/` is an error that says patterns are relative to the fetched tree.
  Files that match no pattern are skipped, which is not a failure.
  An omitted `match`, or `None`, matches everything, and an empty list is an error.
* `match` and `vendor` on a single-file source are errors.
* "Tree fetch SHOULD mirror the upstream.
  We should discourage pollution by mixing extra files with tree fetched ones."
  The whole plan is computed and checked before anything is written, on every call, not only when upstream changed:

| File in the destination | Recorded by an earlier fetch | No record |
| --- | --- | --- |
| Same content as upstream | Nothing to do | Adopt it into the record |
| In upstream, content differs | Overwrite (loud warning if it was edited locally since fetched) | Overwrite |
| Not in upstream, or filtered out | Delete | Stop and complain |
| Recorded file is missing locally | Restore | n/a |

* A file is recorded when the mirror's record lists it: the destination record, or `.kizz.vendor` for a vendored tree.
  A recorded file was edited locally when its hash differs from the recorded one.
* "If mirroring would delete an UNTRACKED file that didn't come from the fetch,
  we should immediately stop and complain so the user can fix it."
  The task fails at that call, nothing is written or deleted, and every offending path is named.
  Other tasks still run.
* Deletions are recorded as write accesses and count as work in the pass.
  A mirror that would write or delete the `.kizz.json` of the directory where kizz runs fails the task at that file,
  as [Never a dependency](#never-a-dependency) says.
  The destination record is written before the first change and again after the files,
  so a call that fails part way still records every file and directory that it wrote.
* The record survives kizz being interrupted or killed.
  After a power loss or an operating-system crash the record of the last call may be lost,
  and the next build then treats that call's files by the "No record" column of the table.
* Each file is written to a temporary file beside it, `.<name>.kizz-fetch.<pid>.<n>`, which is then renamed over it.
  Such a file that a killed kizz left, in a mirror's directory or beside a single-file destination,
  is removed by the next call before it looks for untracked files, with no warning;
  a file whose name only resembles that pattern is untracked as usual.
* Directories that the fetch created are removed when its last file in them is gone.
  A directory that existed before, or that holds another file, is kept, except in a vendored tree,
  whose `.kizz.vendor` records no directories: there a directory that holds a listed file counts as created by the fetch,
  so it is removed once its last file is gone.
* A changed `match` or `ref` continues the same mirror: recorded files that no longer belong are deleted,
  and the record names the new source.
* Overlap is an error that names both fetches: a mirror's destination inside another mirror's,
  whether in this build or recorded by an earlier one,
  or two `fetch()` calls in one build into the same directory from different sources.
  A single-file `fetch()` into a directory that the same build mirrors is an error that names both calls,
  and one into a directory that an earlier build mirrored is an untracked file there.
* An upstream entry that passes the filter and is a symbolic link or a submodule fails the task,
  with an error that names it and its kind.
  Git's executable bit is kept, and a change of that bit alone is applied.
* An entry path that is not valid UTF-8, or has a `.` or `..` component, an absolute path, an empty segment, a NUL,
  a newline or a backslash is rejected before anything is written.
  These path rules also hold for every path that the cache's records of the mirror give,
  so a damaged cache cannot make a mirror write or delete outside its directory.
* A tree's cheap check is the git tree ID at the path, or the S3 listing.
  Listing a tree downloads no file content,
  and content is downloaded only for a file that passes `match` and whose content the store does not hold,
  so only changed files are downloaded and files that `match` skips never are.
* For a tree, `files` of the `fetch_result` is the sorted relative paths that the mirror now holds,
  and `changed` is true when any file was created, changed or removed.
* In normal use the mirrored directory is ignored by Git and its record lives in the cache,
  so the "No record" column covers a fresh cache.
  Mirrors stay out of Git unless they are vendored, and other files stay out of a mirrored directory.

### Vendoring

* `fetch(..., vendor=True)`, for trees only, keeps a mirror that the project commits.
  It creates and maintains `.kizz.vendor` in the destination's root: "a list of all files which should be in this vendored tree now,
  synced with the last vendor operation", with one SHA-256 hash per file.
* `.kizz.vendor` has one line per file: the 64 lowercase hexadecimal digits of the file's SHA-256 hash, two spaces,
  and the file's path relative to the root.
  Lines are sorted by path, in byte order, and the file ends with a newline.
  So `sha256sum --check .kizz.vendor` verifies the tree.
  It holds no URL, no revision and no timestamp, so it changes only when the vendored content changes.
  No path needs the escapes of `sha256sum`, because the entry path rules reject newlines and backslashes.
* With `vendor=True`, the file is the mirror's record and wins over the cache.
  The cache's destination record for the directory is neither read nor written.
  Without the file yet, the "No record" column applies, and the file is then created.
* The file is written only when its content changes, through the same write machinery, after the tree's files.
* `.kizz.vendor` is never mirrored, never deleted by the mirror, never matched by `match`, and never in `files`.
  An upstream file of that name at the tree's root is an error, and one deeper in the tree is an ordinary file.
* A malformed `.kizz.vendor` is an error that names the line: a hash that is not 64 lowercase hexadecimal digits,
  a separator other than two spaces, a path that the entry path rules reject, a path given twice, or lines out of order.
  Reading accepts only the lowercase digits that kizz writes, so a hash with an uppercase digit is malformed,
  although `sha256sum --check` would accept it.
* A `.kizz.vendor` that a mirror without `vendor=True` finds is an untracked file and stops the task,
  with a message that suggests `vendor=True`.
* A vendoring `fetch()` belongs in a task with a name and no targets, run with `kizz run <name>` and then committed,
  so that `kizz build` in CI never rewrites committed files.

### Working offline

* `--offline` is an option of `kizz build` and `kizz run` only.
  `kizz execute` has no task program and no cache, and the option would read as blocking its program's network, which it never does:
  "--offline doesn't mean block any commands that do network from doing network access."
* `--offline` neither blocks nor allows a command's network access in a build or a run:
  the command's `network` argument alone decides, as [Network policy of commands](#network-policy-of-commands) says.
* Offline, kizz never checks upstream and ignores `ttl`, and it uses the content that the store holds.
* Without a store entry, offline use is read-only.
  With `sha256=`, an existing file is checked against the hash: a match is used with no warning, and a mismatch fails,
  naming both hashes.
  Otherwise an existing destination is used as it is, unverified, with a warning that it cannot be verified,
  and nothing is recorded.
  A missing destination fails the task, and so does a remote `load()`.
  With `vendor=True`, the directory is verified against `.kizz.vendor`, and only mismatches are warned about.
* The next online build applies the mirror table as usual.
* After the cache is flushed, the user removes the fetched files and fetches them again.

### Credentials and transport

* Credentials are ambient: they come from the caller environment, for `load()` and `fetch()` alike.
  They are never stored, never printed and never part of an identity or a hash.
* The binary gives the fetchers the caller environment as a map when it builds them,
  and the fetchers never read kizz's process environment themselves.
  The environment reference lists every variable that a fetcher, or a library that it uses, reads.
* GitHub: the token is `GITHUB_TOKEN`, then `GH_TOKEN`, and without either the requests are anonymous.
  The API base is `https://api.github.com`, and `KIZZ_GITHUB_API` overrides it, for GitHub Enterprise and for tests.
  A token is sent over `https` only: when a token is set and `KIZZ_GITHUB_API` is an `http` URL,
  every request is a usage error that names `KIZZ_GITHUB_API`, and nothing is sent;
  an `http` API with no token set is used anonymously.
  A `ref` is resolved with the commits endpoint, the `application/vnd.github.sha` media type and a conditional request,
  and content is read with the contents endpoint and the raw media type at the resolved commit.
  A rate-limit refusal says when the limit resets and suggests a token.
* Git: kizz runs the `git` binary from the caller's `PATH` as an untraced helper, with the caller environment, so ssh agents,
  credential helpers and proxies work.
  Without `git`, a `git+` URL is an error that says `git` is needed only by builds that use `git+` URLs.
  The helper runs in a new session with no controlling terminal,
  with `GIT_TERMINAL_PROMPT=0` and with standard input from `/dev/null`,
  so neither git nor ssh can wait for an answer on the terminal.
  Kizz sets neither `GIT_SSH_COMMAND` nor `GIT_SSH`: the caller's own `GIT_SSH_COMMAND`, `GIT_SSH` and git configuration,
  `core.sshCommand` included, are passed through untouched.
  The process group of that session is killed when the build is cancelled.
  A `git+ssh` or `git+https` URL whose host or user name begins with `-` is refused before `git` runs.
  Each remote has one bare, partial (`blob:none`) repository in the cache.
  `git ls-remote` is the cheap check, and a moved commit whose blob or tree ID at the path is unchanged is "unchanged".
* HTTPS: checks are conditional requests with `If-None-Match` and `If-Modified-Since`, and 304 means "unchanged".
  A server that sends no validator is downloaded at every check and compared by hash.
  Redirects are followed, at most 10, and never from https to http.
  The `headers` of a request go to the URL's origin (scheme, host and port) only, never to another origin that a redirect names.
  Proxies come from `https_proxy`, `HTTPS_PROXY`, `http_proxy`, `HTTP_PROXY`, `all_proxy`, `ALL_PROXY`, `no_proxy` and `NO_PROXY`;
  for each name, the lower-case form wins over the upper-case one when both are set.
  Certificates are checked against the system trust store, honoring `SSL_CERT_FILE` and `SSL_CERT_DIR`.
  The TLS cryptography is `aws-lc-rs`, not `ring`: `rustls` deprecates its `ring` provider, which has no post-quantum algorithms,
  and with `aws-lc-rs` every connection that a fetcher makes offers the hybrid key exchange X25519MLKEM768 first.
* S3: requests are anonymous when no key is set, and otherwise signed with SigV4, using `AWS_ACCESS_KEY_ID`,
  `AWS_SECRET_ACCESS_KEY` and the optional `AWS_SESSION_TOKEN`.
  An access key without its secret is an error that names the missing variable.
  The region is `AWS_REGION`, then `AWS_DEFAULT_REGION`, else `us-east-1`.
  The endpoint is `AWS_ENDPOINT_URL_S3`, then `AWS_ENDPOINT_URL`, else the AWS endpoint of the region,
  and a custom endpoint uses path-style addressing.
  Signing and the endpoint's scheme: with no key set, an `http` endpoint is used anonymously; with keys,
  an `https` endpoint gets signed requests,
  and an `http` endpoint gets signed requests only when its address belongs to the local network address space,
  whether the endpoint names the address itself or a host name resolves to it.
  The local network address space is exactly: loopback `127.0.0.0/8` and `::1`; private IPv4 `10.0.0.0/8`,
  `172.16.0.0/12` and `192.168.0.0/16`; IPv6 unique local `fc00::/7`; link-local `169.254.0.0/16` and `fe80::/10`.
  Every other address is refused, including carrier-grade NAT `100.64.0.0/10`, the unspecified addresses `0.0.0.0` and `::`,
  the documentation, benchmarking, reserved and multicast ranges, and every globally routed address.
  An IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) is judged by its IPv4 address.
  For a host name, `localhost` included, every address it resolves to must pass,
  and the connection is made only to an address that passed the check, with no second lookup.
  Otherwise every operation is a usage error before any request is sent:
  it names the endpoint variable used and the variable the key came from,
  says that signed requests go over `http` only to a loopback, private or link-local address, and holds no key, token or signature.
  A signed request that a proxy would carry to an `http` endpoint is refused the same way,
  and the error says to add the endpoint to `no_proxy`.
  A tree is listed with `ListObjectsV2` under its prefix, following continuation tokens;
  its validator is a digest of the listing's keys, ETags and sizes, keys that end in `/` are skipped, and no entry is executable.
  Kizz uses no profiles, SSO, instance roles or assumed roles: it reads no file under `~/.aws` and contacts no metadata endpoint.
* Timeouts: 30 seconds to connect, and 60 seconds without a byte received or sent; a transfer has no limit on its total time.
  The `git` helper's inactivity has the same bound where git offers the setting,
  through `http.lowSpeedLimit` and `http.lowSpeedTime`.
* The HTTP client is blocking, and it and its name resolver start no thread of their own.
  Ctrl-C aborts a transfer within kizz's interruption grace of 2 seconds.

## Network policy of commands

The network policy of commands was decided on 2026-12-13, as the [decision record](#decision-record) says.
It governs the IPv4 and IPv6 network access of the commands that a task program starts with `run()`.
Phase 26 builds default-deny, and phase 27 the allow-lists.

### Scope of the policy

* Only commands that `run()` starts are checked.
  Kizz's own network use, for its name lookups, `fetch()` and remote modules, is trusted and never restricted.
* Only IPv4 and IPv6 are governed.
  Unix sockets keep their record and their warning, as [Behavior kizz cannot see](#behavior-kizz-cannot-see) says.
  Since the decision of 2026-12-18, Unix sockets have their own policy, `sockets`, and no warning.
* An untraced command, with `untraced = True` or in an interactive task, has no network checks, by definition.
  It needs no `network = True`, and the documentation says so.
* There is no backward compatibility: no environment variable and no warn mode.
  `network = False` now blocks.

### Modes

`network` takes one of three values:

| Value | Meaning |
| --- | --- |
| `False`, the default | Every IPv4 and IPv6 network call is denied: `connect`, and `sendto`, `sendmsg` and `sendmmsg` with an address. Since 2026-12-16 DNS is the exception: every query is intercepted, answered REFUSED, recorded and logged, and it does not kill. |
| A list of strings | Only the listed destinations are allowed, protocol and port aware. Since 2026-12-16 a list no longer adds port 53 of the nameservers of `/etc/resolv.conf`: DNS is intercepted and answered for the listed names. Only this mode uses the name cache and the protocol and port checks. |
| `True` | The earlier behavior for every other call: no checks, any traffic, and connections only recorded and shown by `kizz why`. Since 2026-12-16 its DNS is intercepted and forwarded only to an allowed DNS server, and port 853 and the resolver sockets are refused softly. Since the decision of 2026-12-18 the resolver sockets are left to `sockets`. |

* A denied call is skipped, the command's process tree is killed at once, the whole build is cancelled, and the denial is reported.
  Running steps are cancelled, and no further step starts.
* Loopback is governed like any other address.
  Under `network = False`, a command that talks to a local daemon over TCP is killed; since 2026-12-16 a DNS query,
  for `localhost` or any name, is answered REFUSED instead.
* A rule cannot name "any port".

### Rules

* A rule is `[PROTO:]HOST[:PORT]`.
  `PROTO` is `TCP`, `UDP` or `ANY`, in any case, and by default `ANY`; `PORT` is by default 443.
* `1.2.3.4` is `ANY:1.2.3.4:443`, `dogs.com` is `ANY:dogs.com:443`, and `UDP:1.1.2.3:1234` is UDP to port 1234.
* An IPv6 address needs brackets with a port, as in `TCP:[2001:db8::1]:22`; a bare IPv6 address without a port is allowed.
* `HOST` may be a block of addresses in CIDR form, as the user decided on 2026-12-15: `TCP:140.82.112.0/20:22`,
  `ANY:192.30.252.0/22`, which is port 443, and `UDP:[2a0a:a440::/29]:443`.
  An IPv6 block with a port needs brackets, with the prefix inside them; a bare IPv6 block without a port is allowed.
  The prefix is 0 to 32 for IPv4 and 0 to 128 for IPv6,
  so `/32` and `/128` are one address and `/0` is every address of that family on the rule's port.
* A block matches every address in it, with its rule's protocol and port; an IPv4 block matches only IPv4 destinations,
  an IPv4-mapped IPv6 destination included, and an IPv6 block only IPv6 destinations.
* A block whose host bits are set is a Starlark error that names the block of that prefix,
  so `140.82.112.1/20` suggests `140.82.112.0/20`.
  So are a prefix that is not a number or is too long, a prefix on a host name, and a block of IPv4-mapped IPv6 addresses
  (`::ffff:0:0/96` and the blocks inside it), whose error says to write the IPv4 block.
  Wildcard names stay rejected.
* A rule shows in full with its block, as in `TCP:140.82.112.0/20:22` and `UDP:[2a0a:a440::/29]:443`, also in a denial.
* An invalid rule, a wildcard domain included, is a Starlark error when the program is evaluated, with its location.
* A TCP rule blocks UDP to its address, and a UDP rule blocks TCP.
  MPTCP counts as TCP, and other protocols match only `ANY`.
* An IPv4-mapped IPv6 destination (`::ffff:a.b.c.d`) matches as IPv4.
  Matching ignores the IPv6 scope of a destination, which a rule cannot name.
* Since 2026-12-16 no DNS server needs a rule, because every port 53 query is intercepted; a rule that allows an address on port 53,
  such as `UDP:8.8.8.8:53`, makes it an allowed DNS server.
* The RFC 6724 UDP `connect()` probe of glibc's `getaddrinfo`, as the user restated the rule on 2026-12-13: a UDP `connect`,
  which sends nothing, is allowed when any rule allows its address for any protocol and its port is either a port
  that any rule allows for that address or 0.
  A UDP send with an address stays under the ordinary protocol and port match, and a TCP `connect` to port 0 stays denied.
  A socket connected only by this looser match must send nothing: the tracer shuts it down for writing before the `connect` runs,
  for good, so it cannot send even after a later `connect` that a rule allows exactly; a shutdown that fails denies the call.

### Names and activation

* One in-memory name cache serves each `kizz build` or `kizz run` invocation, shared by all its steps.
  Concurrent requests for the same name, a first lookup or a refetch, share the lookup in flight.
  It is a lookup table and grants nothing, it lives in memory only, and it is never stored.
* A resolver gives each address with the TTL of its A or AAAA record, before any floor: for an answer from hickory's own cache,
  the time left, and for a name of `/etc/hosts`, hickory's fixed one day.
* The cache is TTL aware, as the user decided on 2026-12-15.
  Every TTL has a floor of 30 seconds: a shorter TTL, zero included, counts as 30 seconds.
  Each address expires when its TTL, after the floor, has passed since the lookup that gave it;
  an address that a later lookup gives again takes the later of its two expiries.
  The age limit of an answer is half the smallest TTL among its addresses, after the floor, so at least 15 seconds;
  there is no upper limit, since the cache lives only as long as the invocation.
  The clock is monotonic, and tests give their own.
* Warming a set of names skips IP literals, blocks, and names whose latest answer is younger than its age limit;
  a block is never looked up.
  It asks every resolver for every missing or due name in parallel, A and AAAA together,
  waits for all of them within a timeout of 5 seconds for a batch, and merges the union of their answers into what the cache holds:
  new addresses are added and expired ones dropped, so a name's addresses are the union of all its unexpired answers.
* A refetch that gives no address keeps the unexpired addresses, and the name stays resolved while one is left;
  the failed refetch counts as an answer with the floor TTL, so the next refetch is at least 15 seconds later.
  A name is unresolved when no resolver returned any address and none is left;
  it stays unresolved for the rest of the invocation and is not asked again.
* Only when a step's cache check misses does kizz warm, and so refetch, the names of its rules.
  Nothing looks a name up in the background.
  An unresolved name fails that step before its command starts, naming the name and the resolvers asked.
* The step's policy is then activated against the cache into an allow-list that holds only that step's rules' addresses unexpired at
  that moment, each with its rule's protocol and port, and one entry for each block.
  Since 2026-12-16 the list is live: this activation seeds it, the command's DNS endpoint adds what its lookups return,
  and a check that finds nothing re-reads the cache for the step's names; entries are only added while the command runs.
  A name whose addresses all expired between the warm and the activation fails the step as unresolved.
  The list travels in that command's run request, and no step gains access through the shared cache.
* A cache hit runs nothing: no lookup and no check.

### DNS servers

* Kizz resolves names with hickory-dns (`hickory-resolver`), on a tokio runtime on its own thread started through `kizz-threads`.
  It uses the system configuration, and DoT and DoH through `rustls` with `aws-lc-rs`, the provider that the fetchers use.
* The system resolver, `resolv.conf` and `/etc/hosts` read through hickory, is always used; extra servers add to it.
* `--dns-server SPEC` on `kizz build` and `kizz run` is repeatable and takes a comma list.
  `KIZZ_DNS_SERVERS` has the same syntax, such as `doh:1.1.1.1,dot:9.9.9.9,8.8.8.8`.
* A spec is `[udp:|tcp:|dot:|doh:]IP[:port][#tls-name]`.
  Without a prefix it is plain DNS on port 53, over UDP and over TCP on truncation; `dot` is port 853,
  and `doh` port 443 with `/dns-query`.
  TLS verifies the IP address unless `#name` is given.
  An invalid spec, such as `9.9.9.9.9`, is a usage error that quotes it.
* The option and the variable are additive, as the user decided on 2026-12-13: kizz uses the union of the servers of both,
  without duplicates, plus the system resolver.
  Neither replaces the other, so an invalid spec in either is an error even when both are given.
* These servers serve kizz's own lookups and are never added to any command's allow-list.
  Since 2026-12-16 they, the nameservers of `resolv.conf`, and under a list an address that a rule allows on port 53,
  are the allowed DNS servers, to which kizz forwards a command's intercepted query when the command asked that server.

### Enforcement in the tracer

* `RunRequest` gains `NetworkAccess`: `Deny`, `AllowAll`, or `Allow` with the step's allow-list.
  The matching is pure, in `kizz-trace`.
* Under `Deny` and `Allow`, at the entry of a checked call,
  the tracer copies the call's socket with `pidfd_getfd` and reads its protocol with `getsockopt(SO_PROTOCOL)`.
* If any destination is not allowed, the call is skipped
  (`orig_rax = -1`, result `EACCES`),
  the command's tree is killed at once, and a denial names the protocol, the address, the port and the program.
  For `sendmmsg`, one refused destination blocks the whole call.
* A socket that cannot be inspected is a denial, with a reason that says so.
* After an allowed `connect` returns, `EINPROGRESS` included,
  `getpeername` on the copied socket must equal the approved destination, or since 2026-12-16 the endpoint of a redirect;
  a mismatch kills the tree and reports a denial with both addresses.
  `ENOTCONN` and a failed `connect` prove no mismatch.
  UDP sends without a peer are checked at entry only.
* While checks are on, a non-native socket call (`int 0x80` or x32) is a denial.
* `AllowAll` takes the earlier path for every other call, with no extra system call; since 2026-12-16 it still redirects port 53,
  rewrites reply sources, and refuses port 853 and the resolver sockets softly.
  Since the decision of 2026-12-18, it refuses the resolver sockets only when the request lists them,
  which only `kizz execute` does.
* The program of a denial is the link `/proc/<pid>/exe` of the stopped thread; with a process tree,
  the denial also belongs to the program that its process ran.
* Since the decision of 2026-12-18, `RunRequest` also carries `SocketAccess`: `Deny`, `AllowAll`, or `Allow` with a `SocketPolicy`,
  compared by identity.
  In every `network` mode, a Unix destination of `connect`, `sendto`,
  `sendmsg` or `sendmmsg` that the access does not allow refuses the whole call softly with `ECONNREFUSED`, with no kill,
  no denial and no connection recorded; `AllowAll` costs nothing.
* The own-socket rule, from the same decision: the tracer follows a successful `bind` of a Unix socket by any process of the tree,
  and records the path with the device and inode numbers of the socket file, or the abstract name.
  A later destination is the command's own, and allowed under every mode, when its abstract name is recorded,
  or when its path is recorded and still has those numbers.
  The request's list of resolver sockets, which only `kizz execute` fills, is checked before everything else.

### Engine and reporting

* A denial kills the command and cancels the whole build through the existing cancellation path, and no further step runs.
* The build ends failed: the final line is `build failed`, or `run failed`, and the exit status is 1, never the interrupt status.
  A denial wins over a simultaneous interrupt.
* The denied step's status is `denied`, and its task's failure block names the step, the program, the protocol,
  the address and port, and the step's rules.
* A denied run stores no record and leaves an older record of its key as it was, so the next build runs the step again.
* The warning for network or socket connections now concerns Unix sockets only.
  It is given under `network = False` and under a list; only `network = True` suppresses it.
  Since the decision of 2026-12-18 this warning is removed; a refused Unix socket is reported, not warned about.
* The [observation report](#observation-report-fields) gains protocol and denial fields, as live data only.
  `kizz execute` asks for `AllowAll` and has no network option; since 2026-12-16 its commands get a DNS endpoint too.
* Since 2026-12-16 the names looked up, connection names and soft refusals are reported,
  as [DNS interception](#dns-interception) says.
* Since the decision of 2026-12-18, the engine gives every traced command its step's `sockets` policy,
  and `kizz execute` asks for `AllowAll` with the four resolver sockets refused.

### Nothing about the policy is stored

* The allow-list or policy is never in the step key, never stored, and in neither the step specification record nor the step record.
* The policy adds no change to the schema, and connection records stay as they were: address and port.
* Changing a step's list or the DNS servers never invalidates a cached step.
* Since 2026-12-16 the step record stores the names that its command looked up, as optional fields appended after the last index,
  with no schema change; they record what the command did, like its connections, and are never in the step key.

### DNS interception

DNS interception was decided on 2026-12-16, as the [decision record](#decision-record) says.
It replaces the port 53 allowance: kizz no longer resolves listed names beforehand and leaves port 53 of the nameservers open
for any query; it traps every DNS query of a traced command and answers it itself.
Phase 29 builds it.

* Interception (D1): when a traced command starts, kizz opens a DNS endpoint for it, on `127.0.0.1` and `[::1]`, UDP and TCP,
  on ephemeral ports, so every query is attributed to its command.
  Untraced commands have no interception and no checks.
  The endpoint opens its listeners lazily, one for each pair of protocol and original server that the command asks, at most 64;
  the source port of a reply then names the server, and a command that never uses port 53 opens no socket.
* Redirect (D2): at `connect`, `sendto`, `sendmsg` and `sendmmsg` to port 53 of any address, UDP or TCP,
  the tracer rewrites the destination, same family and length, in tracee memory to the command's endpoint before the call runs,
  and restores the original bytes at the call's exit; `msg_name` is patched likewise.
  It keeps one patch for each address of a process, counted by the calls in flight that share it.
  At the exit it compares the bytes with what it wrote; a difference is a denial under `False` and under a list,
  and is only left unrestored under `True`.
  A call that cannot be redirected, because the write failed or no endpoint was given, is refused softly in every mode.
  On unconnected sockets, a `recvfrom`, `recvmsg`
  or `recvmmsg` whose source is the endpoint has it rewritten back to the original server,
  so resolvers that check the source accept the reply.
  Connected sockets are covered by the `connect` redirect alone.
  The peer check after `connect` accepts the endpoint of a redirect.
  An IPv6 nameserver when `[::1]` is unavailable is refused softly with `ECONNREFUSED`.
* Answering (D3), with `hickory-proto` for the wire format and no `hickory-server`: under a list,
  an A or AAAA question for a listed name or an allowed alias is synthesized from the shared name cache, whatever server was asked,
  with the time left until the address expires, at least 1 second,
  and its addresses join the live list with the rule's protocol and port before the reply is sent.
  A question of another type is relayed raw from the asked server when it is an allowed DNS server,
  and otherwise from the first system nameserver only, with no failover, SERVFAIL when it does not answer within 5 seconds.
  Under `network = True` and in `kizz execute`, every question is forwarded to the asked server when it is allowed,
  and answered REFUSED as not an allowed DNS server otherwise.
  An unlisted name is REFUSED and recorded, like probing a missing file, and never stops the build;
  under `False` every query is REFUSED, recorded and logged, and no longer kills the command.
  CNAME and HTTPS/SVCB alias targets of an allowed answer become queryable,
  and the `ipv4hint` and `ipv6hint` addresses of an HTTPS or SVCB answer join the live list;
  other types for allowed names are answered and add no address.
  A message that is not one ordinary question is answered REFUSED where a reply can be built, with no reply otherwise.
  Each distinct name is recorded once for each step, with a count.
* The live allow-list (D4): it is a `DashMap` of one command, from address to protocols, ports and source name,
  written by the endpoint and read by the tracer at each check.
  An address is allowed when the command's own lookup of a listed name or allowed alias returned it,
  when the warm name cache holds it for a listed name, or when it matches a listed IP or CIDR rule.
  Protocol, port and probe matching stay as they are.
* Fallback (D5), with no new syntax: kizz still warms every listed name before a step whose cache check missed,
  which covers `/etc/hosts`, `nss-myhostname`, mDNS and DoH.
  The live list is seeded from the cache at activation,
  and a check that finds nothing re-reads the cache for the step's listed names, without a lookup;
  entries are only added while a command runs.
* Resolver-bypass sockets (D6): in every mode a `connect` to `/run/systemd/resolve/io.systemd.Resolve` or to the `nscd` socket,
  `/run/nscd/socket` or `/var/run/nscd/socket`, each also under the other spelling of `/run`, is refused softly with `ECONNREFUSED`,
  so glibc falls back to `files` and `dns`.
  A non-empty `KIZZ_ALLOW_NSS_RESOLVE` or `KIZZ_ALLOW_NSCD_SOCKETS` turns either off; they are not in the step key.
  Since the decision of 2026-12-18, the refusal is replaced by `sockets` for builds and `kizz run`, `kizz execute` keeps it always,
  and the two variables no longer exist.
* Encrypted DNS (D7): a `connect` or a send to TCP or UDP port 853 is refused softly in every mode, `True` included.
  DoH on port 443 cannot be told apart and is handled like any HTTPS.
* Reporting (D8): for each command, the names looked up, each with its answered addresses or REFUSED with its reason, and its count;
  connections and denials name the name they came from, such as `connect to TCP 140.82.112.3:443 (github.com)`.
  This holds in every mode, in live output, in the observation report, and in the step record shown by `kizz why`.
  Soft refusals are live data only.
  DNS is never a dependency.
* What it replaces (D9): the port 53 allowance goes; the glibc probe rule and its write shutdown stay.
  Kizz's own build names GitHub by plain names in place of CIDR blocks; `github_network`,
  `github_rules` and `github_cidrs` stay in `stdlib/service/github.star`.
* Tests (D10) use loopback and fake upstream DNS servers only, as [Testing](#testing) says.
  They cover glibc, musl and Go clients, TCP DNS, listed, unlisted, alias, SVCB-hint and CNAME names, `network = False`,
  forwarding under `True`, a bypass to `8.8.8.8:53`, port 853, the resolver sockets and their variables, the reply-source rewrite,
  the peer check, an IPv6 nameserver without `::1`, the report and `kizz why`, an unchanged step key,
  and two parallel builds on one cache.
  Since the decision of 2026-12-18 the two variables no longer exist, and their tests go with them.

### Limits of the policy

* Enforcement is by resolved address, protocol and port, so a destination that shares addresses, such as a shared CDN,
  is only as exclusive as its operator makes it.
* The checks see `connect` and sends with an address.
  A socket that arrives already connected, inherited or passed over a Unix socket, is not checked.
* `bind` and listening are not governed.
* Since the decision of 2026-12-16, a command's own lookups of a listed name are answered from kizz's name cache,
  so a name whose addresses rotate is no longer denied for it; a tool that uses DoH only is covered by the warm cache.
* DoH on port 443 cannot be told apart from other HTTPS, so its names are neither seen nor recorded.
* A racing thread can still swap the address of an unconnected send to port 53 between kizz's write and the kernel's read,
  as it can for any allowed send.
* Since the decision of 2026-12-18, `sockets` has the limits of its own: a socket inherited already connected, `socketpair`,
  and a socket inherited already bound or bound without a name are not covered, and `bind` and `listen` are never refused.
  The file of an own socket can be replaced between the check and the kernel's lookup,
  an inode number can be reused after the tree's socket is gone, and an abstract name stays allowed for the rest of the run.

### Documentation and tests of the policy

* The pages describe the policy: `starlark.md` the `network` argument; `command-line.md` the options, the variable,
  the denial report and the warnings; `caching.md` that the allow-list is not a dependency;
  `execute-report.md` the protocol and denial fields; and `fetching.md` that `fetch()` is unaffected.
  They state the CDN sentence and the limits above plainly.
* Kizz's own `run` steps pass under default-deny.
  `network = True` goes only on the commands that actually need the network,
  and once allow-lists work those commands get allow-lists instead, as a working demonstration of the principle.
* Tests use loopback and the fake resolver only.
  They cover blocked and allowed TCP and UDP, a protocol and a port mismatch, `sendmmsg`, the glibc probe,
  that the build stops and nothing else runs, per-step scoping, unresolved names failing their step,
  and several resolvers where one fails.
  Since 2026-12-16 they also cover each item of the test list of [DNS interception](#dns-interception),
  with fake upstream DNS servers that they start on loopback, in place of DNS to the system nameserver.

## Explaining decisions

Kizz records why every command ran and prints it, so nobody has to guess why something keeps rebuilding.

These are the reasons:

* never run: there is no record for this step
* the task program changed: its block, or a named loaded module; a remote module is named by its canonical URL,
  with its old and new revision
* the arguments changed: old and new, word by word
* the environment changed: which variables were added, removed or changed, with values shown only with `--verbose`,
  because values can be secrets
* the working directory, `stdin`, capture mode, ignore patterns, `track` patterns, `timestamps` or `machine` changed
  (since the decision of 2026-12-18 a changed `stdin` shows text as before, bytes as `<N bytes>` and a file as its path)
* inputs changed: every changed path, first with how the command used it, its [access kinds](#access-kinds-of-a-changed-input),
  then what changed about it (it appeared or disappeared, or its content, size, type, permissions, owner, timestamps,
  extended attributes, directory entries, entry order or link target changed, or, for a path that was not read,
  each field that differs), and, as a separate note after the change, who last wrote it: this command on its previous run,
  another task's command or program in this build, a command or task program of an earlier build, or something outside kizz
* the machine state that the step names changed: each changed value, old and new
* the command is marked `always`
* its task is marked `cache=never`
* the task is interactive, so the command is untraced and runs every time
* `kizz run --no-cache` was given
* the previous run could not be cached, and why: with each file that something other than the command changed while it ran,
  after the command read it, as `changed by something else while the command ran`, or each system call that the tracer does not know

When a step re-runs because of a file that it, or another step, writes on every build, the explanation says so directly,
for example: "re-ran because `~/.cache/go-build/ab/...` changed; this command writes that file and also reads it".
A step that re-runs in consecutive builds for the same self-inflicted reason gets a loud warning,
and the user can decide whether to add an ignore pattern.
A command that rewrites its own input reruns at most once for it, in the next pass,
so the warning arises when a step that runs in every build, because it is marked `always`, its task is marked `cache=never`,
or it reruns for a self-inflicted reason itself, writes an input of the step,
or when a command changes the content of its own input on every run and its builds stop before it settles,
which the early stop of [Order of execution](#order-of-execution) makes a failed build.
Wherever that warning is printed whole, by `kizz why`, under `--verbose` and in a build's summary when warnings are not held,
it is a [detail](#explaining-decisions): the step, its command and the reason, ended with `:`,
then each input in backticks on its own line, indented by two spaces:

```text
warning: step 1 of kizz.md:10 (Check) (`cat a.txt b.txt`) re-ran in consecutive builds for the same self-inflicted reason, and the build itself changes these inputs every time; add an ignore pattern for any that is not a real input:
  `a.txt`
  `b.txt`
```

Under `--explain` the same reason follows the step's reasons as `warning: re-ran in consecutive builds …:`, with the same list.
The one line of the kind `self-inflicted reruns` in a build's held warnings is unchanged: it holds a count, never an input.

`kizz build` prints a short status from the [fixed vocabulary](#statuses) for each task and step that ran, never the detail.
The detail of a reason, its reason and its list, is printed under `--verbose`, by `--explain` and by `kizz why`, in one form:

```text
ran because:
  the previous run could not be cached: 1 file changed after the command read it:
    `Cargo.lock`: changed by something else while the command ran
  1 input changed since:
    read  `src/lib.rs`: content changed (hash differs); last written by something outside kizz
```

* The reason is on its own line, ended with `:` when a list follows.
  The reasons are indented by two spaces under `ran because:`.
* Each entry of a list is on its own line, indented by two spaces more than its reason: the path in backticks, or the name, then,
  when it has a note, `:` and the note, such as `written by this command` or what changed and who last wrote it.
  An entry of changed inputs begins with its [access kinds](#access-kinds-of-a-changed-input), before its path.
  A further line about an entry, such as the direct explanation of a self-inflicted input, is indented by two spaces more.
* A list is never joined with commas or run together on one line.
  This holds for every list-valued explanation: changed inputs, files changed after the command read them,
  system calls that the tracer does not know, the parts of a changed task program, the words of changed arguments,
  environment variables, changed machine values, the patterns of `ignore`, `track` and `machine`
  (each old and each new one on its own line, as `old: X` and `new: X`, or `none`),
  the inputs of the warning for consecutive self-inflicted reruns,
  the files of the warning for files changed by something else during a run,
  the connections of the warning for network or socket connections
  (since the decision of 2026-12-18 that warning is removed, and the refused Unix sockets are listed instead),
  the paths of a failure block that the task looked for and did not find, and, in `kizz why`,
  untracked `/proc` and `/sys` accesses and connections.
* Under `--verbose` a list longer than 20 entries shows its first 20 and then one line, `… and N more`;
  a list of 20 or fewer is shown whole.
  `--explain` and `kizz why` give every entry, with no cap.
* Environment values keep their rule: names in the detail, values only with `--verbose`.
* `kizz run` prints, for each command it runs, a one-line reason: each reason with the count of its list in parentheses,
  such as `the arguments changed (2 words)`, never the list itself; changed inputs name the first self-inflicted one directly,
  or else the first one as `` <kinds> `path`: <change> ``, such as `` read `src/lib.rs`: content changed (hash differs) ``,
  and count the rest, as `, and 2 more inputs changed`.

`--explain` prints the full reasons under each step line and the narration of each pass.
`kizz why` prints the reasons stored by the most recent build.
For each step, it also shows how the command ended, its exit code or signal, and,
when the task is selected by `<kizz.md>:<line>` or with `--verbose`, its whole stored output;
otherwise it shows the number of output lines.
It reads only what the store already holds, and only the canonical database, so a run's results appear after its merge.
`kizz why` also lists each step's untracked `/proc` and `/sys` accesses, one to a line with their access kinds,
so the user can decide whether any should be tracked.
It also lists each step's connections to the network and to Unix sockets, one to a line.
Since the decision of 2026-12-16, it also lists the names that each step's command looked up, one to a line,
with their answered addresses or the reason they were refused, and their count.
Since the decision of 2026-12-18, it also lists the Unix sockets that each step's command was refused,
and shows the `inline_shell_reason` of a step; `kizz why --inline-shell-reasons [<target>]` lists those reasons.
It also lists the system calls that a step made and that the tracer does not know, when there are any, one to a line.
For every command of an interactive task, `kizz why` shows its command line, the reason that the task is interactive,
so the command is untraced and runs every time, and how it ended, with no observed accesses.
For a command marked `interactive = True` it also states that no output is stored because the command had the terminal.
For each step, `kizz why` also shows its step metadata: the run duration, when the step last ran, when it was last restored,
the total runs, the cumulative and the average run time, and the total hits,
for example `cached; 37 hits, last restored at …; ran 4 times, 56s in total, 14s on average`.
The average is the cumulative time divided by the runs; a step that was never hit shows no restore time.

Kizz also records the fetches of each task's last run, remote modules included, with the task.
When a task runs in several passes of a build, its record combines them:
a later pass that asked upstream replaces the earlier pass's decision and revisions,
while a later pass that made no upstream call and no download
(`reused`, `fresh`, `immutable`, `at_commit` or `offline`)
keeps them, so a check or download made earlier in the build is never hidden; the counts add up the files of every pass,
and a file is counted once, since a fetch writes a file only when its content differs.
`kizz why` shows them, and so does the report of `kizz run --output`.
Each names the source's canonical URL, its kind, its old and new revision, the counts of files written, removed and adopted,
and how kizz decided:

* checked and changed
* checked and unchanged
* fresh by `ttl`, with the age of its last successful check
* reused from this build
* read at the commit of the remote module that loads it by a relative path, which the cache holds
* immutable
* offline
* reused after a failure, with the error

`--explain` prints the full decision for every fetch.
In the output of `kizz build`, a fetch that changed files or failed is a step line of its task, with the count of files;
an unchanged fetch prints nothing.
A fetch reused under `on_failure="reuse"` prints nothing during the build, but `kizz why` shows it with its error,
as it shows one reused under `"warn"`.
When a remote module changed since the previous build, kizz prints the warning that [Remote modules](#remote-modules) describes.

### Access kinds of a changed input

Every changed input of an explanation says first how the command used the path, its access kinds, and then the concrete change,
field by field where kizz compared fields.
A probe is not a read, and the user who wonders whether a path is safe to exclude needs to know which it was.
The kinds come from the kinds that the step [recorded](#what-is-recorded) for the path, in one fixed vocabulary:

* `read`: the command read the content.
  Its change is that the content changed (hash differs), or a metadata field that a read file is also compared on.
* `exec`: the command ran the path as a program, or the kernel loaded it to run one: the program changed.
* `list`: the command read the directory's entries: entries appeared (`+ name`) or disappeared (`- name`), or their order changed.
* `xattr`: the command read or listed the extended attributes: which attributes changed.
* `probe`: the command checked only existence or metadata and never read the path, so kizz never hashed it: each differing field,
  old and new.
* `missing`: the command looked for the path and did not find it, and now it appeared.
  `missing` is no recorded access kind: an input whose change is that it appeared has the one kind `missing`,
  whatever kinds the step recorded for it.
* `write`: the command wrote the path.
  It is listed only when the input is self-inflicted, or when write is the only kind recorded for it,
  because a path that was only written is not something the command consumed.
* `unknown`: the input holds no access kind.
  An explanation never fails for it; it shows `unknown` alone.
  A cache of another schema version is refused whole, so a record that kizz reads holds the kinds,
  and `unknown` appears only for an input whose record holds none.

The strength order is `read`, `exec`, `list`, `xattr`, `probe`, `missing`, `write`, `unknown`.
`xattr` stands between `list` and `probe`, because reading attributes is more than checking existence, and `write` comes last,
because a path that was written was not consumed.
An input that the command used several ways lists every kind, in that order, joined with `+`, such as `read+probe` or `read+write`.
Its first kind, the strongest, is its summary kind: the [status](#statuses) counts inputs by it,
and the records of `kizz build --json` and `kizz run --output` name it as `kind`.

The kinds begin the entry's line, padded with spaces to the width of the longest kinds label of its list, then two spaces,
then the path in backticks, `:` and the note.
The note is the change, then `; last written by ...`, which stays a separate note after the change.
The further line of a self-inflicted input and the warning for consecutive self-inflicted reruns are unchanged.

These are the texts of a change:

* Content: `content changed (hash differs)`; when the summary kind is `exec`, `the program changed (hash differs)`.
* Metadata of a path that was not read: `metadata only, not read, so not hashed:` and each differing field as `name old → new`,
  joined with `, `.
  The names are `size`, `modified`, `changed`, `inode`, `device`, `mode`, the permission bits in four octal digits, and `owner`,
  as `uid:gid`, in that order.
* Any other change of an input whose summary kind is `probe`: `not read, so not hashed:` and the text of that change.
* Appeared: `looked for and not found, now appeared`.
* Entries: `entries changed:` and each entry as `` + `name` `` (appeared), `` - `name` `` (disappeared) or `` ~ `name` ``
  (type changed),
  joined with `, `, at most 10 of each group and then `and N more`; `entries changed` alone when the names were not kept.
  Order: `order of entries changed`.
* Extended attributes: `extended attributes changed:` and the names in the same `+`, `-` and `~` form;
  `extended attributes changed` alone when no name is known.
* Type: `type <old> → <new>`, such as `type file → directory`, or `type changed` when the check cannot name both.
* Disappeared, permissions, owner, size, timestamps and link target keep their texts.

A time, `modified` or `changed`, is printed as seconds since the Unix epoch with nine decimals, as every time of a change is.
A time of day would hide a change of less than a second or of a whole day, and would depend on a time zone.

```text
ran because:
  2 inputs changed:
    read   `src/lib.rs`: content changed (hash differs); last written by something outside kizz
    probe  `/run/.containerenv`: metadata only, not read, so not hashed: inode 1234 → 5678, modified 1764756131.000000000 → 1764756463.000000000; last written by something outside kizz
```

A step whose run rewrote some of its own inputs, as [Results that are not cached](#results-that-are-not-cached) says, has,
under that step in `kizz why`, `--explain` and the `--verbose` detail, a list headed `rewrote N of its own inputs:`,
such as `rewrote 1 of its own inputs:`, with one entry for each rewritten file, its kinds such as `read+write` or `exec+write`:

```text
rewrote 2 of its own inputs:
  read+write  `mise.toml`: rewritten by this command, content changed; runs again next pass
  read+write  `mise.lock`: rewritten by this command with the same content
```

In the run that follows, the reason is that inputs changed,
with the entry `` read+write  `mise.toml`: rewritten by this command, content changed; last written by … ``,
the writer as for any input, and the status `changed (1 read)`.
A race file keeps its uncacheable explanation, `changed by something else while the command ran`.

Kizz never decides whether excluding a path, by an ignore pattern, is safe: only the user knows what the command does with it.
The kinds tell the user what the command did:

* `read` and `exec`: the content reached the command.
  Excluding the path means that a change to it no longer runs the command, so its result can be stale.
* `list`: the command saw which entries the directory holds, and its result can depend on them.
* `xattr`: the command saw the attributes, and its result can depend on them.
* `probe`: the command learned only that the path exists, or its metadata, and never its content.
  Excluding it gives up the cases where the command acts on that metadata.
* `missing`: the command looked for the path and went on without it; now that it exists, the command can behave differently.
* `write`: the build itself changes the path, which is the case of a self-inflicted rerun.
* `unknown`: kizz cannot tell how the path was used.

The command-line reference has a table, one row for each kind, of what the command did with the path,
what a change of it can mean for the command's result, and what an ignore pattern for it gives up.

## Order of execution

* Within a task, commands run in program order.
* Tasks run one at a time until everything works: `--sequential` is the default,
  and `--parallel` exits with an error until parallel execution exists.
* By default, parent directories come before their subdirectories, sibling directories come in sorted order,
  and task blocks come in file order.
* After each build, kizz records which tasks consumed paths that another task wrote, including directories another task wrote into.
  A task that reuses the same cached steps throughout the build keeps its previously learned producers.
  A task writes a path through its commands and through its program's `fs.write`, `fs.write_json` and `fetch()`.
  A write to a device is no output and joins no tasks, as [Database](#database) says of last writers.
  The next build runs those producers before their consumers and keeps the default order where there is no such edge.
  Where the cache has learned nothing about a task, the edges of the [preload file](#preload-file) give its producers;
  the cache's learned order, when present, wins.
* Every pass tries every selected task; a failed task does not stop the pass.
  The one exception, decided on 2026-12-13, is a denied network call of a command, which stops the pass and the build:
  see [Network policy of commands](#network-policy-of-commands).
* If any command ran during a pass, or a task program changed a file with `fs.write`, `fs.write_json` or `fetch()`,
  kizz checks every selected task again in another pass; a write to a device changes no file.
  A task whose recorded inputs changed runs again: one whose inputs a later task wrote,
  or one that failed and whose looked-for dependencies have since appeared.
  A task whose inputs did not change is a cache hit, and a failed one fails again from the cache without running.
  A pass runs nothing when no command ran in it and no task program changed a file.
  A `run()` that fails without a record before kizz asks the tracer to start its command is not a command that ran.
  A build settles in the passes up to and including the last one that ran a command or changed a file, or in one pass if none did.
  After such a pass, the final pass, which runs nothing, only confirms the build and is not counted.
  A first build may take extra passes to settle; later builds usually settle in one, because the order has been learned.
  A command marked `always` runs at most once per build, when a pass first reaches it; later passes reuse its result.
* A task is unsettled at the end of a pass when it does work in the next pass: it runs a command, or its program changes a file,
  because of what that pass changed.
  The work of pass 1 is what the build was asked to do, not a set of unsettled tasks.
  The build ends when a pass does no work, so no task is unsettled; it succeeds if no task failed in that pass, and fails otherwise.
* The early stop: at the end of pass K, for K of at least 3,
  when the tasks that did work in pass K are exactly those that did work in pass K-1, the same tasks stayed unsettled,
  and kizz stops and fails the build.
  So a task that changes its own input on every run stops at the end of pass 3,
  and a step that rewrites its input once and then leaves it alone settles in two passes.
  A build that would settle only after the same tasks did work in two passes in a row,
  such as a formatter that needs three runs to reach its fixed point, fails by the early stop.
* The limit: when pass N still did work and the early stop does not apply, kizz stops and fails the build.
  N counts every pass, the confirming one included, so with `--max-passes=1` a build succeeds only if nothing runs.
  When both rules apply at the same pass, the early stop is the one reported.
  `kizz build --max-passes=N` sets N, smaller or larger than the default.
  The default is 10 when the order of the selected tasks is learned: when every selected task is known,
  because the cache learned its dependencies for the target expression or a preload hint names it.
  Otherwise the build is a learning run, also when one selected task is new and under `--no-preload` with a cold cache,
  and the default is the larger of 10 and one more than the number of selected tasks.
  So with a learned order, a build whose order is stale across a chain of more than nine tasks stops at 10 passes,
  and its failure names `--max-passes`.
* Either way kizz names which rule stopped the build, the tasks that did work in the last pass,
  and the paths that keep changing and who writes them, as [Failures](#failures) says.
* A missing file is a dependency, never a scheduling signal: kizz never pauses a process to wait for a file to appear.

## Preload file

The cache cannot be committed, so a CI run without one would lose the learned task order and rediscover it over extra passes.
`.kizz.json` preloads kizz with what it would otherwise discover or infer, starting with the learned build order.
It is not configuration: the user does not configure kizz through it, and it is only a hint.

### The one directory

Kizz reads and writes `.kizz.json` only in the directory where kizz runs: the current directory of `kizz build`,
where discovery starts.
A file of that name in a subdirectory is never read, because the directory a build starts in changes the discovered order.
A build in `crates/` uses `crates/.kizz.json`.
A project commits the file of the directory where its CI runs.
There is no migration from an earlier name: a file named `kizz.preload.json` is neither read nor removed, and is an ordinary file.

`kizz build` writes this one project file by default, and `--no-save-preload` stops it.
It is the only file of a project that kizz itself writes outside a task program, its fetches and its mirrors.
Kizz's own writes of it are no task output.
The sentences of [Cleaning up the cache](#cleaning-up-the-cache) about cache commands stay true: no cache command touches it.

### Never a dependency

The `.kizz.json` of the directory where kizz runs is never a dependency of any step or task, in every target.
A build writes it, so a step that lists that directory or probes for files in it would otherwise run again on every build.
The rule holds in every command that records accesses: `kizz build` and `kizz run`, for their commands and their task programs.
`kizz execute` records no dependencies: its report shows what its program touched, that file included.

* Step records: every access to the file, whether a read, a probe, a write or an access to its extended attributes,
  is dropped from the step record and counted with the step's other [ignored accesses](#user-exceptions).
* Writes: the two writers of the file are handled differently.
    * A task program's write of the file, whether by `fs.write()`, `fs.write_json()`, `fetch()` or a mirror,
      and whether it would create, change or remove it,
      fails the task at once with an error that names the file and says that kizz owns it, and nothing is written.
      It fails by every spelling of the path that resolves to the file: relative, with `./` or `..` parts, absolute,
      or through a symbolic link to it, and also when the file already holds exactly the text.
    * A command's write of the file is not blocked and not reported,
      because kizz cannot stop a command from opening a file for writing; a build whose command does that is a pathological build,
      not a kizz bug.
      The write stays ignored: it makes no last-writer entry and no learned-order edge.
* Learned order: the file makes no learned-order edge, so it neither orders tasks nor gives a build another pass.
* Listings: the recorded listing of the directory where kizz runs leaves out the file's entry,
  and so does the listing that a later cache check compares with it.
  Its appearing, changing or disappearing therefore never makes a step run again and never changes a listing comparison.

It is not configurable: no option, no `kizz.md` setting and no ignore pattern turns it on or off.
A `.kizz.json` in any other directory, a subdirectory of the directory where kizz runs included, is an ordinary file.

### Format

The file's top-level format is 1.
The `order` section has format 2 and maps each target expression to a list of task identities in execution order.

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

Kizz uses the same target expression it uses for task selection,
with repeated targets removed and the remaining targets in their original order.
A format 1 order section can be read for migration.
Its edges have no target expression, so they supply no ordering hints.

### Task identity

The task identity is its `kizz.md` path relative to the build directory, followed by `#` and the task's name,
or its heading when it has no name.
Identities must be unique in the project to appear in the file.

### Reading: a hint, never a failure

Invalid files and sections produce a warning.
Kizz ignores unknown task identities and uses the first occurrence of a repeated identity.

### Merging with the learned order

Kizz reads the list for the current target expression and filters it to the selected tasks.
The list supplies ordering hints for tasks whose dependencies the cache has not learned for that expression.
Cached dependencies for that expression take precedence.
A hint that would close a cycle is skipped.
Other target expressions do not affect this merge.

### Writing

A successful build that selected tasks replaces only the current target expression's list.
Kizz derives the list from the cache's learned dependencies between selected tasks.
It places producers before consumers using the same traversal as the scheduler, with discovery order for independent tasks.
A cycle is broken where that traversal encounters it, and each task is listed once.

Kizz preserves the sequences for other expressions and the file's unknown ordinary top-level keys.
An unchanged list leaves the file and its modification time intact.
A save migrates a legacy order section to format 2, retaining the newly learned sequence for the expression just built.
Kizz preserves a file or section with a newer format.

### Options and commands

* `kizz build --no-preload` does not read the file.
  It still saves the file, regenerated, unless `--no-save-preload` is given too.
  When it saves, kizz still reads the file, only to compare and to preserve; it then reports no warning about what it finds,
  and an unusable file is replaced silently.
* `kizz build --no-save-preload` does not write the file.
  It is recommended in CI, so that a build never dirties a checkout.

Only `kizz build` reads or writes the file and has these options.
`kizz run` neither reads nor writes it, since it runs one task and has no use for an order, and it does not accept the options.
`kizz list`, `kizz why`, `kizz cache clean`, `kizz cache reset` and `kizz execute` never read, write or delete it.

### Schema

The file's JSON Schema is published at `https://sakura-industries-llc.github.io/kizz/schemas/kizz.schema.json`,
from `docs/static/schemas/kizz.schema.json` in the repository `https://github.com/Sakura-Industries-LLC/kizz`.
That address is the schema's `$id` and the `$schema` of the file kizz writes.
The schema uses the dialect JSON Schema 2020-12, whose metaschema is `https://json-schema.org/draft/2020-12/schema`.

The schema declares every key the file may hold, its own metadata keys included.
Every property has `"readOnly": true`, a `title` and a `description`, and the sections have a `title` and a `description` too,
so that an editor does not offer to change the file.
`$schema` is a string with `format: uri` whose `examples` hold the published address, so the schema is no stricter than kizz,
which accepts a file whose `$schema` differs.
`$format` is `{"type": "integer", "minimum": 1}` at both levels, so a newer file stays valid,
and its description names the file and section formats.
The top level and `order` require `$format`.
A format 2 order requires `targets`.
No object forbids additional properties, so unknown sections and unknown `$` keys stay valid.

## Failure and interruption

There is no fail-fast and no `--keep-going`: a build tries everything.
The one exception, decided on 2026-12-13, is a denied network call of a command, which stops the build at once.
This is the first version of the rule, to be refined later.

* A task fails when its program calls `fail()`, raises an error, calls `run()` with `expect` and gets an unexpected exit,
  or runs a command whose program cannot be found or started.
  It also fails when a remote module or a `fetch()` fails, as [Failure policy](#failure-policy) says.
  With `--fail-unchecked`, a task also fails when it leaves a non-zero exit unchecked.
  When the build ends, kizz prints the error,
  the Starlark stack and the captured output of the failing command in the task's [failure block](#failures),
  never while the build runs.
* A failed task does not stop the build: the pass continues with every other task, including tasks that may consume its outputs.
  The one exception, decided on 2026-12-13, is a denied network call of a command, which stops the pass and the build:
  see [Network policy of commands](#network-policy-of-commands).
* Kizz cannot tell why a task failed.
  If any of its commands looked for a path and did not find it (`ENOENT`), the task may have failed because that path was missing,
  or it may be failing for another reason.
  Kizz does not guess: when a path a failed task looked for appears, the task runs again, because it is no longer missing.
* A failed task whose missing paths are all still missing, and whose other inputs are unchanged, has nothing new to try:
  in later passes it fails again from the cache without running.
  As for any task, a change to anything else it depended on also runs it again.
* A bare program name without `PATH` and an invalid `ignore` or `track` pattern fail their task before kizz starts anything.
  Kizz checks both before the cache check, so every pass of a build fails such a call the same way.
* When a pass runs nothing and failures remain, nothing those tasks looked for has appeared, so kizz stops.
  The build fails with exit status 1.
  Each failed task has its [failure block](#failures) when the build ends, with the paths it looked for and did not find,
  since any of them may be the cause.
* Steps that finished before a failure keep their cache entries.
* On Ctrl-C, kizz starts nothing new, the running command receives the interrupt, and its result is not cached.
  Kizz kills every process of the command that is still running 2 seconds after the interrupt.
  A fetch in progress is aborted within the same 2 seconds, and nothing partial is stored.
  Kizz then closes the clone's database, merges it back into the canonical one, releases and deletes the lock file,
  and exits with status 130, as [Cache clones](#cache-clones) says.
  While an [interactive command](#interactive-commands) runs, Ctrl-C belongs to that command and interrupts no run,
  as [Interactive tasks](#interactive-tasks) says.
* A command whose network call its `network` argument does not allow is killed at once, and the build is cancelled:
  running steps stop, nothing new starts, and no record of the denied run is stored.
  The build fails with exit status 1, and the task's [failure block](#failures) shows the denial,
  as [Network policy of commands](#network-policy-of-commands) says.

### Kizz never panics

Kizz never panics: a failure is an error that kizz handles, and a panic is a bug.
The workspace lints forbid code that panics, and `clippy.toml` bans the library calls that panic when the system refuses them.

* Every thread that kizz starts goes through one helper, in `kizz-threads`, which never panics.
* When the system cannot start a thread for the moment (`EAGAIN`), the helper waits and tries again, up to 10 times.
* The waits are 100, 200, 400, 800, 1,600 and 3,200 milliseconds, then 4 seconds four times: 22.3 seconds in all.
* Any other error, or a tenth retry that fails, is an error that names the thread and the system's error.
* A thread that a command's tracer cannot start fails the command's step, and so its task.
* Anywhere else, kizz prints the error and exits with the status of its own errors: 2, or 125 for `kizz execute`.
* A command's parallel work, hashing included, runs on one worker pool of at most 4 threads, never on a global pool.
* SurrealKV, built from kizz's patched copy, never panics when a thread cannot start, as [Database](#database) says.
* Discovery walks on the worker pool, and the store's runtime starts no thread of its own.
* The fetchers start no thread of their own: their HTTP client and its name resolver start none,
  and any thread that a fetcher needs goes through `kizz-threads`.
* A write to standard output or standard error that fails, such as one to a closed pipe, is dropped, and kizz goes on.
  It fails no step, task or command, and it changes no exit status.
* Every other call that can panic, such as a `RefCell` borrow or `split_at`, uses a form that cannot.
* The workspace lints and `clippy.toml` ban each kind of call that can panic, so that new code cannot bring one back.
* Kizz does not prevent a stack overflow, such as one in Starlark's garbage collector when a program nests values too deeply.
  It catches the overflow instead, with its own handler of `SIGSEGV` and `SIGBUS`, and stops in a controlled way.
  The handler runs on an alternate signal stack, which the main thread and every thread that `kizz-threads` starts have.
  Each of those threads records the guard region of its stack when it starts, where the handler can read it safely.
  The handler acts only on a fault that the kernel reports at an address in the guard region of the faulting thread.
  It then only makes calls that are safe in a signal handler, and it allocates nothing, takes no lock and never panics.
  It writes a fixed error to standard error, which names the task whose program kizz was evaluating, when there is one.
  It deletes the lock file when kizz holds one, and exits with the status of kizz's own errors: 2, or 125 for `kizz execute`.
  It hands every other fault to the handler that was there before, so a real crash is never swallowed.
  A command that kizz still traces dies with it, because the kernel kills a tracee whose tracer ends.
  The cache stays as a crash leaves it, the run's clone becomes an orphan that the next lock holder recovers,
  and the next build runs normally.
  When kizz cannot install the handler, it prints a warning and runs without it, so an overflow aborts kizz as before.
  A thread that cannot get its alternate stack or its guard region runs without them, and its overflow aborts kizz as before.

## Observing any command with `kizz execute`

`kizz execute` runs one program, traces its whole process tree, and writes an [observation report](#observation-reports).
It needs no `kizz.md`, no repository and no cache.
It shows what an existing build or tool touches, which helps to diagnose it before anything moves to kizz.
It is a diagnostic tool: it never restricts the program, and it never caches anything, so every run executes the program.
Its program's network access is allowed and recorded, as under `network = True`, and `kizz execute` has no network option.

* Everything after the required `--` is the program and its arguments, and the program runs without a shell.
* A program name without `/` is looked up in the caller's `PATH`, as `run()` looks one up in the task's.
  Each location that the lookup checks is an observation of the command's first program, as it is a dependency in a build.
  Without `PATH` in the caller's environment, a name without `/` is not found.
* The program gets the caller's whole environment, unchanged, and the caller's working directory.
* It keeps kizz's standard input, output and error, process group and session, and kizz mixes nothing into them.
* Kizz ignores `SIGINT` and `SIGQUIT` while the program runs, as `time` does, and the program gets their default action.
* Kizz forwards a `SIGTERM` or `SIGHUP` that it receives to the program, so one sent to the process group arrives twice.
* A signal that kizz was started with ignored stays ignored, for kizz and for the program.
* Ctrl-Z stops kizz with the program, and `fg` continues both.
  A traced process may still run after Ctrl-Z until its next traced system call or signal, where it waits for kizz.
  A stop signal sent to a traced process alone, such as `kill -STOP`, does not keep it stopped.
* Kizz waits for the whole process tree to end, then writes the report to `<file>`.
  An existing `<file>` is written in place, truncated first; a missing one is created through a hidden file renamed to it.
  The program never sees the report, and the directory that holds `<file>` must exist before the program starts.
* The report is written whatever happened: the program exited, failed, was killed or could not start, or tracing failed.
* If kizz itself is killed, the traced processes die with it, and no report is written.
* Kizz never opens the cache, never takes its lock, and never creates a cache directory.

Exit status:

* the program's exit code, or 128 plus the number of the signal that killed it
* 127 when the program is not found, and 126 when it is found but cannot be run or started
* 125 when kizz itself fails after it accepted the command line: the tracer failed, or the report could not be written
* 2 for a command-line error, as for every kizz command, such as a missing `--output` or a missing directory for it

## Running one task with `kizz run`

`kizz run <name>` makes kizz a command runner: it finds the task named `<name>` and runs its program once.

* Discovery is the same as for `kizz build`: the current directory and every directory below it.
* The task whose `kizz.md` is the fewest directory levels below the current directory wins.
* Two tasks of that name at the same level are an error that lists each with its path.
* A name that no task has is an error that lists the task names under the current directory.
* The words after `--` are the task's arguments, which its program reads as `task.args`, and nothing else follows the name.
* Under `kizz run`, `task.selected` is empty, because no target selected the task.
* The task runs once: no other task runs, and no pass follows, even when its program changes a file.
* It uses and updates the cache as a build does: it takes the cache lock briefly, builds against a [clone](#cache-clones),
  and merges it back when it ends.
* `--no-cache` runs every command of the task, as if each had `always = True`, and still records each result.
* No option forces caching: a command marked `always`, or of a task marked `cache=never`, always runs.
* `--explain`, `--fail-unchecked`, `--cache-unknown-syscalls`, `--offline` and `--dns-server` work as they do for `kizz build`.
* A denied network call fails the run with `run failed` and exit status 1, as in a build.
* A command's `stdin` is what its `run()` gives, or `/dev/null`, as in a build,
  unless it is an [interactive command](#interactive-commands), which has the terminal.
* Without `--quiet`, kizz prints each command as it starts, then its output as it comes, as if every `run()` had `stream = True`.
  A cache hit prints its command marked as cached, then replays its stored output.
* `kizz run --quiet`, with `--quiet` written after `run`, prints in the [format of a build](#output-of-a-build): no live output,
  the task and step lines, the held failure block and warnings, and the final line with the verdicts `run succeeded`,
  `run failed` and, when Ctrl-C interrupts it, `run interrupted`.
  The global option, written before the command, as in `kizz --quiet run <name>`, only leaves out the banner.
* `--output=<file>` writes an [observation report](#observation-reports) of the commands of the run.
  `--compact` and `--json` shape it as they do for `kizz execute`.
  Each command that ran is the root of its own process tree, and the task program's own accesses are an entry of their own.
  A cache hit is listed as cached, without observations, so `--no-cache` observes every command.
  `--compact` or `--json` without `--output` is a usage error.
  A report that cannot be written is an error, and a run that otherwise succeeded then exits with 2.
* Unchecked non-zero exits warn after the run, and `--fail-unchecked` fails the task, as in a build.
* Exit status: 0 when the task succeeds, 1 when it fails, 2 for usage and configuration errors, and 130 when interrupted.

### Interactive tasks

A task marked `interactive=true` is an interactive task, and `kizz run` is the only command that runs it.
Its `run()` calls marked `interactive = True` give their command the terminal,
as [Interactive commands](#interactive-commands) says.
Every command of the task, marked or not, is untraced and never cached, and runs every time it is reached;
an unmarked one has `/dev/null` or the text of `stdin=` as its standard input and is captured as usual.

The terminal check:

1. When `kizz run` has selected an interactive task, it checks that interactivity is possible before any of the task's program runs:
   before the first statement of the program is evaluated and before any command, marked or not, starts.
   The check is made once, here.
2. The precondition is that kizz's standard input is a terminal.
   Standard input that is closed, `/dev/null`, a pipe or a file fails it.
   Any other precondition that kizz needs to give a command the terminal is checked at the same point, by the same rule.
   Standard output and standard error are not checked.
3. When a precondition fails, the task fails at once with exit status 1, as a failed task and not as a usage error.
   The message names the task, says that it is interactive and needs a terminal, and names the precondition that failed.
4. Nothing of the task runs, no step record is stored, and kizz closes its clone, merges it back and releases the locks.
5. The check depends on the task's mark alone:
   an interactive task whose program would reach no interactive command fails the same way without a terminal.
   No second check is made when an interactive command is reached.
6. The usage errors below come first, with exit status 2; the terminal check follows, and the program starts only after it.

Options:

* `--quiet`, written after `run`, and `--output=<file>` are usage errors, with exit status 2, for an interactive task.
  `--compact` and `--json` need `--output`, so they cannot be used.
  Whether a task is interactive is known only after discovery, so these errors are found after kizz has made its clone,
  unlike the other report-option errors, which are found before it.
  Nothing of the task runs, and kizz closes its clone, merges it back and releases the locks.
* `--no-cache`, `--explain`, `--fail-unchecked`, `--cache-unknown-syscalls`,
  `--offline` and the global options work as for any task.

Output: the `run` line of every command of an interactive task prints before it starts, as for any command,
with the reason that the task is interactive, so the command is untraced and runs every time.
Kizz prints nothing while it runs, and the summary counts it among the commands that ran.

Signals while an interactive command runs are handled as `kizz execute` handles them:

* Kizz drops `SIGINT` and `SIGQUIT`, which the terminal delivers to the command itself, in kizz's process group.
  So Ctrl-C belongs to the command and does not interrupt the run.
* Kizz forwards a `SIGTERM` or `SIGHUP` that it receives to the command once.
  The run is then interrupted once that command has ended: nothing new starts, kizz closes the clone's database, merges it back,
  releases the lock, and exits with 130.
* A signal that was ignored when kizz started stays ignored and is never forwarded.
* Ctrl-Z stops kizz with the command, as for `kizz execute`.
* A command that Ctrl-C killed is like any command that a signal killed: its result has `rc = None` and `signal = 2`,
  `expect` fails the task, and without `expect` the program decides, with the warning for an unchecked exit if it never looks.
  The run is not interrupted by it.

Outside an interactive command, also in an interactive task, `kizz run` handles signals as for any task: Ctrl-C cancels the run,
and `SIGTERM`, `SIGHUP` and `SIGQUIT` keep their usual action.

`kizz list` ends the line of every task that has a name with `; runnable, interactive` or `; runnable, not interactive`.
A task without a name gets no addition, and the summary line does not change.
An interactive task also shows the option word `interactive=true` among its options:

```text
kizz.md:5 (Count the words) [ci] name=count; runnable, not interactive
kizz.md:13 (Greet) [] name=greet interactive=true; runnable, interactive
kizz.md:21 (Check) [ci]
3 tasks in 1 kizz.md file.
```

The records of `kizz build --json` and the observation report do not change: a build never runs an interactive command,
and `kizz run --output` is refused for an interactive task.

## Observation reports

An observation report says what its commands touched, organized by process, for people and for programs.
`kizz execute` writes one for the command it runs, and `kizz run --output` one for the commands of its task.
It aggregates what the tracer saw: each path appears once in its scope, with every access kind and outcome it had.

* Each command has its arguments, its program, its working directory and its outcome.
* The outcome is `exited`, `signaled`, `not_found`, `not_executable`, `start_failed` or `failed`.
  `exited` gives the exit code, `signaled` the signal number, and the others an error message.
  `not_found` and `not_executable` mean a missing or unrunnable program, and `start_failed` another failure to start.
  `failed` means that kizz or its tracer failed, and the report then says that the trace is incomplete.
* A command that came from the cache is listed as cached, without observations.
* The report says whether each command was traced completely, and lists every reason that one was not.
  A reason is a non-native system call, an untraceable call, an unknown system call, a tracer failure or another tracer reason.
  An unknown system call makes the report incomplete, although a build may cache the run with `--cache-unknown-syscalls`.
* Every observation is reported, `/proc` and `/sys` included; ignore patterns and other rules of builds do not apply.
* The totals count the commands, the cached commands, the processes, the programs that are not inherited and the paths.
  They also count the paths of each access kind and the connections.
* For `kizz run`, the report also lists the task's fetches, with how kizz decided each,
  as [Explaining decisions](#explaining-decisions) says.

A report is hierarchical unless `--compact` is given, and both forms come from the same observations.

* A hierarchical report lists each command's processes in the order they started, each under the process that created it.
* Each process has its number, its process ID, its parent's number, its status, and its programs in order.
* Each program has its path, its arguments and whether it is inherited, then its observations and connections.
* A compact report combines the observations of every process of every command into one set, with each path once.
* The combined observations of a hierarchical report are exactly those of the compact report of the same run.
* Paths are sorted, and commands, processes and programs keep their order.
* When kizz started no process for a command, its tree holds one process without a process ID or status.
  Its program is the name that kizz looked up, with the locations the lookup checked.

A report is text unless `--json` is given.

* Text is for reading: a header with the completeness and the totals, then each command and its processes.
  Text groups each program's paths by access kind, and gives each path's outcomes after it.
  Under each command, text lists its changed inputs in the form of
  [Access kinds of a changed input](#access-kinds-of-a-changed-input).
* JSON is for programs: it names its format, `kizz-execute`, and its version, 1.
  A new field may appear without a new version, but a field that changes its meaning or disappears raises the version.
  JSON is indented by two spaces and ends with a newline.
* Paths and arguments that are not valid UTF-8 appear with each invalid sequence replaced by U+FFFD, in both forms.
* Text escapes each backslash and control character of the strings that it shows, such as paths, arguments and messages.
  Here the control characters are U+0000 through U+001F, U+007F through U+009F, and the separators U+2028 and U+2029.
  A backslash is written as `\\`, a newline as `\n`, a tab as `\t`, and a carriage return as `\r`.
  Any other control character is written as `\u{`, its code in lowercase hexadecimal without leading zeros, and `}`.
  For example, the escape character U+001B is written as `\u{1b}`, and U+0000 as `\u{0}`.
  So no string can break its line, and the escapes never make two different strings read alike.
  JSON keeps its standard escaping, and the escapes of text do not apply to it.

### Observation report fields

The top-level object has these fields, in this order:

* `format`: `kizz-execute`
* `version`: 1
* `mode`: `hierarchical` or `compact`
* `complete`: whether every command that ran was traced completely
* `totals`: the totals, an object
* `commands`: the commands, in the order they ran
* `task_program`: for `kizz run`, the task program's own accesses; otherwise `null`
* `fetches`: for `kizz run`, the task's fetches; otherwise `null`
* `observations`: in a compact report only, every observation of the report
* `connections`: in a compact report only, every connection of the report

`totals` has `commands`, `cached`, `processes`, `programs`, `paths` and `connections`, each a count.
Its `kinds` object counts the paths of each access kind: `read`, `probe`, `list`, `write`, `exec` and `xattr`.

A command has these fields, in this order:

* `argv`: the arguments, starting with the program as given
* `program`: the absolute path of the program, or `null` when the lookup found none
* `cwd`: the working directory
* `cached`: whether the result came from the cache
* `outcome`: an object whose `kind` is the outcome, with `code` for `exited`, `signal` for `signaled`, and `error` otherwise
* `complete`: whether the command was traced completely, or `null` when it came from the cache
* `incomplete`: the reasons that it was not, each an object
* `changed_inputs`: for `kizz run`, the inputs that changed since the command's previous run, in both forms;
  empty for a cached command, for one that ran for another reason, and always under `kizz execute`, which has no cache
* `processes`: in a hierarchical report only, the processes in the order they started

A reason has a `kind`: `non_native_system_call`, `untraceable_system_call`, `unknown_system_call`, `tracer_failed` or `other`.
Its `detail` describes it; `number` is an unknown call's number, and `process` its process in a hierarchical report.
A changed input has `path`, `kind`, `kinds`, `change`, `detail`, `fields`, whose objects have `name`, `old` and `new`, `added`,
`removed`, `retyped`, `writer` and `self_inflicted`,
with the meanings of the `input` record of the [machine format](#machine-format).
They are new fields of version 1, which a new field leaves unchanged.

A process has these fields, in this order:

* `id`: its number, unique in the report and counting from 1 across every command
* `pid`: its process ID, or `null` when kizz started no process
* `parent`: the number of the process that created it, or `null`
* `exit`: how it ended, or `null` if the tracer did not see it end It is an object whose `kind` is `exited`, with `code`,
  or `signaled`, with `signal`.
* `programs`: its programs, in order

A program has `path`, `args`, `inherited`, `observations` and `connections`.
An observation has `path` and `access`, an object that maps each access kind of the path to its outcomes.
An outcome is `ok`, an error name such as `ENOENT`, `errno` followed by a number, or `unknown`, and `ok` comes first.
A connection has a `kind`, `ip`, `unix` or `abstract`, and an `address`, a `path` or a `name` to match.
Since the decision of 2026-12-13, a connection of kind `ip` also has `protocol`: `TCP`, `UDP` or `protocol <n>`,
or `null` when the tracer did not read it, as under `network = True`.
A command also has `denial`: `null`, or an object with the system call, the `protocol` or `null`, the `address` and port,
the `peer` of a mismatch or `null`, the `program`, the process and the reason.
These fields are live data, never stored, and new fields of version 1.
Since the decision of 2026-12-16, a command also has `lookups`, the names that it looked up, each with `name`, `count`, `addresses`,
`result`, `answered` or `refused`, and `reason`, `unlisted`, `network_false`, `not_an_allowed_dns_server` or `null`.
A connection of kind `ip` and a denial also have `hosts`, the names that their address came from, as an array.
A command also has `refusals`, the soft refusals of its run, each with `kind` and `target`; they are live data, never stored.
Since the decision of 2026-12-18, a refusal's `kind` is `unix_socket` for a Unix socket that `sockets` does not allow,
and `resolver_socket` only under `kizz execute`.
`task_program` has `task`, the task as output names it, and, in a hierarchical report, `observations`.
`fetches` lists the task's fetches, remote modules included, in the order its program made them, and is the same in both forms.
A fetch has these fields, in this order:

* `url`: the canonical URL, which never holds a password, and holds a user name only for `git+ssh`
* `kind`: `file`, `tree` or `module`
* `decision`: how kizz decided, one of `changed`, `unchanged`, `fresh`, `reused`, `at_commit`, `immutable`,
  `offline` and `reused_after_failure`
* `old_revision` and `new_revision`: each a revision, or `null`
* `age`: for `fresh`, the seconds since the last successful check; otherwise `null`
* `error`: for `reused_after_failure`, the error of the failed check; otherwise `null`
* `stale`: whether a stored or on-disk copy was used after a failed check, or unverified offline
* `written`, `removed` and `adopted`: the counts of files that the fetch wrote, removed and adopted

## Crates and module boundaries

```text
crates/
  kizz/              the binary: command line (bpaf), terminal output (console), banner (build-info),
                     and the scheme registry of the fetchers
  kizz-core/         the engine, with no Linux code: discovery, Markdown, Starlark runtime, step keys,
                     cache checks, explanations, ordering, observation reports and running kizz execute,
                     and the fetch policy: remote load(), fetch(), mirroring and vendoring
  kizz-fetch/        the fetch interface: the URL grammar and canonical form, fragment options and their expansion,
                     the fetcher trait, the scheme registry, validators, error classes and a fake fetcher
  kizz-fetch-net/    the fetchers for https and http, github, git and s3
  kizz-resolve/      the name lookup interface: host names, the resolver trait with a TTL for each address, the clock
                     of the name cache, DNS server specs, the parser of resolv.conf nameservers, a fake resolver and
                     a fake clock
  kizz-dns/          the hickory-dns resolvers, for the system configuration and for each extra DNS server
  kizz-store/        the cache location, the lock files, the SurrealKV store of typed records, stamps,
                     cache clones, the merge and compaction, and the content files of the fetch store
  kizz-threads/      the one place that starts threads, waiting and retrying while the system cannot start one
  kizz-trace/        the tracer interface: the run request, the result, the process tree, access kinds,
                     the tracer trait and the platform queries of the core: extended attributes, machine state
                     and error names
  kizz-trace-linux/  the ptrace and seccomp-bpf tracer
```

* `kizz-core` depends on `kizz-trace` and `kizz-store`, never on `kizz-trace-linux`.
* Only the binary wires in the Linux tracer.
* Every kizz crate that starts a thread does so through `kizz-threads`, which depends on no other kizz crate.
* `kizz-threads` also holds kizz's handler of stack overflows, because it sets up every thread that kizz starts.
* `kizz-core` names the task that it evaluates, and `kizz-store` the lock file that it holds, through `kizz-threads`.
* Tests of `kizz-core` use a fake tracer.

Fetching follows the tracer's pattern:

* `kizz-fetch` is the interface and has no network dependency.
* `kizz-fetch-net` holds the real fetchers.
  Only the binary depends on it: it registers the fetchers and gives the registry to the engine.
* `kizz-core` depends on `kizz-fetch`, never on `kizz-fetch-net`.
  It owns the fetch policy: the memo of each build, `ttl`, offline use, the failure policy, remote `load()`, `fetch()`, mirroring,
  vendoring and explanations.
  Its tests use the fake fetcher of `kizz-fetch` and never touch the network.
* `kizz-store` holds the source and destination records and the content files of the fetch store.
  It depends on `kizz-fetch` for the validator that a source record keeps, and on nothing else of the fetch crates.
* A fetcher has two operations.
  `resolve(source, previous validator)` is the cheap check: it answers "unchanged", or a new validator and resolved revision,
  such as an ETag, a Last-Modified time, a commit ID, a blob or tree ID, or an S3 ETag or listing.
  `get` streams the content of one file at a resolved revision to a sink, and never needs the whole file in memory.
  For trees, `list` returns the entries, each with its relative path, upstream ID, optional size, executable bit and kind;
  the size is known only when the upstream listing gives it, and no caller requires it.
  Listing a tree downloads no file content, so only the files a caller asks for are downloaded, one by one or in one batch.
* A fetcher is stateless and decides no policy.
  The caller supplies the previous validator, and the store keeps the bytes,
  because `fetch()` must restore a deleted destination and `--offline` must serve content.
* The scheme registry, fixed when kizz is compiled, maps each scheme to its fetcher.
  An unknown scheme is an error that lists the supported schemes.

Name lookups for the [network policy of commands](#network-policy-of-commands) follow the same pattern:

* `kizz-resolve` is the interface and has no network dependency and no DNS library.
* `kizz-dns` holds the hickory resolvers.
  Only the binary depends on it, and it gives the resolvers to the engine.
* `kizz-core` depends on `kizz-resolve`, never on `kizz-dns`; its tests use the fake resolver of `kizz-resolve`.
* `kizz-trace` holds the network access of a request, the allow-list with its pure matching, and the denial.

[DNS interception](#dns-interception), decided on 2026-12-16, keeps these boundaries:

* `kizz-trace` also holds the live allow-list, the redirect interface that a request carries,
  which gives the endpoint address for a protocol and an original server or none, and the soft refusals of a result.
* `kizz-trace-linux` holds the memory write, the redirect, the restore, the reply-source rewrite and the soft refusals.
  It has no DNS knowledge and no new dependency.
* `kizz-resolve` holds the interception interface, with no DNS library: a question, a verdict, the decider trait,
  the endpoint factory trait, and fakes.
* `kizz-dns` holds the wire format, through `hickory-proto`, and the endpoint with its sockets, on its tokio runtime thread.
  Only the binary depends on it.
* `kizz-core` holds the answering policy, as the decider of one command,
  with the allow-list writes and the record of names looked up; its tests use the fakes and open no socket.
* The binary wires the endpoints of `kizz-dns` into the engine, for `kizz build`, `kizz run` and `kizz execute`.

## Technology

Kizz is written in Rust, edition 2024, with a minimum Rust version of 1.100.
The command line and output use the same libraries as the cbork CLI: `bpaf` with derive, `console`, `anyhow` and `build-info`.

| Purpose | Crate | Version when planned |
| --- | --- | --- |
| Command line | `bpaf` with `derive` | 0.9.28 |
| Terminal output | `console` | 0.16.6 |
| Application errors | `anyhow` | 1.0.104 |
| Library error types | `thiserror` | 2.0.21 |
| Version and banner | `build-info`, `build-info-build` | 0.0.47 |
| Hashing | `blake3` with `rayon` and `mmap` | 1.8.2, pinned by `starlark` 0.14.2 |
| Task programs | `starlark` | 0.14.2 |
| Markdown | `pulldown-cmark` | 0.13.5 |
| Database | `surrealkv`, built from kizz's patched copy in `vendor/surrealkv` | 1.0.0, re-vendored at 1.4.0 |
| Records and step keys | `minicbor` with `derive` | 2.3.1 |
| JSON | `serde_json` | 1.0.154 |
| Ignore patterns | `globset`, `regex` | 0.4.20, 1.13.1 |
| Concurrency | `rayon` | 1.12.0 |
| In-memory concurrent cache | `dashmap` | 6.2.1 |
| Linux system calls | `libc` | 0.2.191 |
| Signals | `signal-hook` | 0.4.5 |
| Test fixtures | `tempfile` | 3.27.0 |
| URL percent-decoding and encoding | kizz's own, in `kizz-fetch` | none |
| SHA-256, for `sha256=`, `.kizz.vendor` and SigV4 | `sha2`, without default features | 0.11.1 |
| HTTP client | `ureq` with `rustls-no-provider` and `socks-proxy`, with kizz's own name resolver and TCP connector | 3.5.2 |
| TLS | `rustls` with `aws-lc-rs`, `prefer-post-quantum`, `std` and `tls12` | 0.23.48 |
| TLS trust store | kizz's own reader of `SSL_CERT_FILE`, `SSL_CERT_DIR` or the distribution's bundle, with the PEM parser of `ureq` | none |
| HMAC, for SigV4 | `hmac` | 0.13.0 |
| S3 listings | kizz's own reader of the small XML documents of S3 (a `ListObjectsV2` page and an error), in `kizz-fetch-net` | none |
| DNS resolution, for `network` lists | `hickory-resolver`, with DoT and DoH through `rustls` and `aws-lc-rs` | chosen in phase 27 |
| Runtime of the resolvers, on one thread of their own | `tokio`, current-thread | chosen in phase 27 |

File locking uses `std::fs::File::lock`, which is `flock` on Linux.
The fetch crates add only dependencies that start no thread of their own in the kizz process.
Each new license is added to `deny.toml` with a comment that names the crate that needs it,
and this table names each direct dependency that is chosen.

## Development workflow

* Cargo builds the workspace.
  Kizz builds itself with the documented tasks in `kizz.md`.
  Bootstrap installs kizz and uses it to install the pinned tools.
  `mise.toml` pins cargo-deny, cspell, rumdl and Ruff, installed with `mise install`.
  Kizz uses the executable on the task's `PATH` when it meets the pinned minimum,
  and otherwise resolves the pinned install with `mise which`.
  Only the installer tasks install tools.
  Ruff formats `*.star` recursively through `ruff.toml`, excluding build output and vendored code.
  Rumdl delegates Starlark fenced blocks to Ruff for formatting and checks through `.rumdl.toml`.
  Only formatting is applied; Python lint rules do not apply to Starlark.
  Each task declares its environment names; only matching `.env` values override them.
  Moon is not used.
* These settings are copied from cbork:
    * the `[workspace.lints]` tables in `Cargo.toml`: Clippy pedantic as errors; errors for `unwrap`, `expect`, `panic`, indexing,
      unchecked arithmetic and missing documentation, private items included; and the rustdoc lints
    * `clippy.toml`, with its allowances for tests and `msrv = "1.100"`
    * `rustfmt.toml`, which uses nightly rustfmt options
    * `.rumdl.toml`, adding `starlark` to the custom code-block languages
    * `cspell.json` and `.config/dictionaries/project.dic`
    * `deny.toml`, with `AGPL-3.0-only` as the first-party license
* `clippy.toml` also bans the library calls that panic when the system refuses them, such as `std::thread::spawn`.
  Kizz's crates use fallible forms instead, and in them only the helper of `kizz-threads` calls `std::thread::Builder`.
* Source files carry the same copyright and SPDX header as cbork, with `AGPL-3.0-only`;
  files under `stdlib/` carry `Apache-2.0` instead.
* Anyone adding spelling words, parallel subagents included, only appends lines to `.config/dictionaries/project.dic`.
  The `fix` target sorts the file case-insensitively and removes duplicates.
  The `ci` target checks ordering and uniqueness.
  Case variants collapse into one entry, so add only the canonical form.
* Tests never use the real cache: every test that runs the engine sets `KIZZ_CACHE_DIR` to a temporary directory.
  Tests never use the real network either, as [Testing](#testing) says.
* `Cargo.lock` is committed, unlike in cbork, because kizz is a binary.
* The documentation site is a Zola site in `docs/`, with its own templates and styles and no theme or framework.
  Its only script is the asciinema web player of the demo, on one page, with the demo's SVG as its fallback.
  `zola --root docs build` builds it into `docs/public/`, which Git ignores, and fails on a broken internal link.
  Its pages link to each other with Zola's `@/` links, so the build checks every one, and external links are not checked.
  The Markdown and spelling checks cover its pages, front matter included.
  Every page has a sidebar that stays in view while the page scrolls, and scrolls on its own when longer than the window.
  It lists each section and page, and each command, Starlark global and member of the two reference pages as a direct link.
  Zola's table of contents of those pages generates their entries, so a new heading appears without a change to the templates.
  The options of each command and the entries of `run()` are in collapsible `<details>` elements that are closed by default.
  The members of `env`, `fs`, `task` and `json` are open by default, so every command, global and member is one click away.
* `vendor/surrealkv` holds SurrealKV 1.4.0 with kizz's patch, which `[patch.crates-io]` uses instead of the published crate.
  The workspace excludes it, and the format, Markdown and spelling checks skip it.
  Only the changes that `vendor/surrealkv/KIZZ-PATCHES.md` lists may differ from the published crate.

The [build tasks](kizz.md) define the quality gate, `kizz build fix+ci`.
Kizz has no Justfile: the gate is the only validation command, run from the worktree.
Kizz builds with itself, so when a change to kizz is needed for the gate to pass, `./bootstrap.sh` runs first from the worktree,
so that the installed kizz is built from it, and then the gate runs.
The target expression selects both sets of tasks and runs shared tasks once per pass.
A shared task uses `"fix" in task.selected` to decide whether to fix or check.

* `fix` sorts the dictionary and runs the automated fixers.
* `ci` checks dictionary order and formatting, runs lints and tests, builds documentation,
  verifies dependency policy and builds release binaries.
  Build commands let Cargo refresh `Cargo.lock` as needed.
  The advisory check reports findings without failing the gate, and `deny.toml` ignores no advisory.
  The dependency bans, licenses and source checks must pass.

The runnable task `demo` records the terminal demo of the README and the documentation site, as `kizz.md` documents.
No build tag runs it, so neither `fix` nor `ci` needs `asciinema` or `svg-term`.
It is run before `kizz run release`, and the release flow commits its recording and the web player that it fetches;
the gate never writes them.

## Implementation plan

Run `kizz build fix+ci` in the task worktree to validate changes to the current implementation.
Phases 1, 2 and 3 depend only on phase 0, so separate implementers can build them in parallel.
Phase 8 depends only on phase 5, so it can be built alongside phases 6 and 7.
Phases 11 through 21 build [network assets](#network-assets), each after the phases that its dependencies name.
Nothing a user can reach changes before phase 15, and each later phase documents what it makes visible.
Phase 22 builds the [output of a build](#output-of-a-build).
Phase 23 builds the [preload file](#preload-file).
Phase 24 names the [access kinds](#access-kinds-of-a-changed-input) of each changed input in explanations,
compares self-written inputs by content, and replaces the fixed pass limit with the settling rule and `--max-passes`.
Phase 25 builds [interactive tasks](#interactive-tasks).
Phases 26 and 27 build the [network policy of commands](#network-policy-of-commands): phase 26 default-deny,
and phase 27 the allow-lists and kizz's own DNS lookups.
Phase 29 builds [DNS interception](#dns-interception), decided on 2026-12-16, and phase 30 the recorded demo.
Phases 31, 32 and 33 build the decision of 2026-12-18: the Unix socket policy, the kinds of `stdin` with `fs.file()`,
and the inline-shell check.
Phase 34 builds the agent skill of the decision of 2026-12-19, `kizz skill`.

### Phase 0: workspace scaffold

* The Cargo workspace with the five crates, and the lint and formatting settings copied from cbork.
* The `rumdl`, `cspell` and `cargo-deny` configuration, with `README.md` and this plan passing the Markdown and spelling checks.
* The `kizz` binary with every subcommand parsed; every subcommand prints a scaffold message in the cbork stub style.
* The complete tracer interface in `kizz-trace`: the run request, the result, access kinds, errors and the tracer trait.
* `kizz build` accepts `--sequential`, the default,
  and rejects `--parallel` with an error saying that parallel execution is not implemented yet.

Acceptance: `kizz --help` lists every subcommand, each subcommand prints its stub message,
`kizz build --parallel` fails with the not-implemented error.

### Phase 1: Linux tracer

Depends on phase 0.

* Process start with `ptrace`, `PR_SET_NO_NEW_PRIVS` and the seccomp-bpf filter, with tracer options that follow forks,
  clones and `exec` and kill the traced processes if kizz dies.
* Decoding of the tracked system calls, resolution of relative paths, and reading results at system-call exit.
* `ENOSYS` for `io_uring_setup`, and incomplete-trace reporting for non-native system-call interfaces.
* Feeding `stdin`, split and merged capture, live echo of output, and cancellation.

Acceptance, with real processes:

* `cat` reports a read, `test -e` on a missing path reports a probe, and `ls` reports a directory listing.
* A shell script that creates, renames and removes files reports each write.
* Commands run by child processes and by threads are traced.
* Relative paths resolve correctly after `cd` and through directory descriptors.
* Merged capture keeps the exact order of interleaved writes.
* Exit codes and signals are reported correctly, and cancellation stops the whole process tree.

### Phase 2: cache store and lock

Depends on phase 0.

* The cache location from `KIZZ_CACHE_DIR`, `XDG_CACHE_HOME` and `HOME`.
* The lock file: exclusive `flock`, the holder's details, the waiting message and its updates, deletion on exit,
  takeover after a crash, and the inode check.
* The SurrealKV store with typed CBOR records encoded with `minicbor`, prefix scans, multi-record transactions and a schema version.

Acceptance:

* A second process waits and prints the first process's details.
* After the holder is killed with `SIGKILL`, the next build takes the lock at once.
* The lock file is gone after a clean exit.
* Records survive closing and reopening the store, including after a crash.

### Phase 3: discovery and tasks

Depends on phase 0.

* Concurrent discovery of `kizz.md` files from the current directory, with no git filtering,
  following symbolic links to directories except those that would recurse.
* Parsing of task blocks: targets, the nearest heading, line numbers, and the warning for untagged `starlark` blocks.
* Target expressions joined with `+`, and task selection.
* `kizz list`.

Acceptance: fixture trees covering hidden directories, `kizz.md` files that git ignores
(found and used),
symbolic links to directories, including one that would recurse (skipped with a warning) and a `kizz.md` reachable through two paths
(run once), backtick and tilde fences, nested fences, untagged blocks, invalid target names, and a stable order.

### Phase 4: Starlark runtime

Depends on phase 3.

* The dialect and the globals: `run`, `env`, `fs`, `task`, `load`, `print` and `fail`.
* The task environment rules and the dotenv parser.
* File and JSON operations, with every access recorded against the task.
* Module loading, with the task program hash covering every loaded module.
* The boundary to the engine: a step executor that the runtime calls for each `run()`.

Acceptance, with a fake step executor:

* The environment starts empty, and `inherit`, `load_file` with defaults, `set`, `unset` and `clear` behave as specified.
* `expect` fails the task only on unexpected exit codes; without it, `run()` always returns.
* Captured output passed through arguments, `stdin` or the environment reaches the next step's specification.
* JSON round-trips, and a write with unchanged content leaves the file untouched.
* Editing a loaded module changes the task program hash.
* Calling `run()` while a module loads is an error.

### Phase 5: engine and cache

Depends on phases 1, 2 and 4.

* Step keys: the deterministic `minicbor` encoding and the BLAKE3 key derivation.
* Program lookup through the task's `PATH`, recording every location checked.
* Recording path states after each step, concurrently, applying the user's ignore patterns.
* Cache checks with the size, metadata and hash rules, the two-second rule, and metadata refresh.
* Replaying the exit status and output on a hit, `always`, and the results that are never cached.
* The in-memory concurrent cache of file states.
* The `/proc` and `/sys` rules with `track`, and metadata-only records for files that were not read.

Acceptance, with a fake tracer and real files:

* An unchanged step is a cache hit.
* A same-size content change is caught by hashing, and a size change is caught without hashing.
* A touched file that was read, with unchanged content, is a cache hit, and its new metadata is stored.
* A new entry in a listed directory, or a file appearing where a lookup found nothing, re-runs the step.
* Changes to the environment, the arguments, the task block or a loaded module re-run the step.
* An `always` step that rewrites identical content leaves the steps that depend on it cached.
* A file that was only checked is never hashed, and a change to its metadata re-runs the step.
* An access under `/proc` or `/sys` is recorded and shown by `kizz why`, but never causes a re-run unless it is tracked.

### Phase 6: explanations

Depends on phase 5.

* Every reason kind, comparison of step specifications through the step-position records, and last-writer attribution.
* The warning for steps that keep re-running for a self-inflicted reason.
* `kizz why`, the one-line reasons in `kizz build`, and `--explain`.

Acceptance: golden-output tests for every reason kind, including a step that writes a file and also reads it.

### Phase 7: the build command

Depends on phase 6.

* Taking the lock, discovery, the default and learned order, passes until nothing runs, and the non-convergence error.
* Failure handling: every task is tried, and failed tasks run again when a dependency they looked for appears.
* Ctrl-C handling and the build summary.

Acceptance, end to end with the real tracer and a temporary cache:

* Two tasks in the wrong order settle in two passes on the first build and in one pass on the second.
* Building in a subdirectory and then in a parent directory reuses the subdirectory's results.
* A second build that starts while the first holds the cache lock waits for that short hold and reports what it is waiting for.
* An interrupted build leaves no lock file and no cache entry for the interrupted command.
* A task that fails because a file it looks for does not exist yet runs again, and succeeds, once a later task creates it.
* A task whose program a later task builds runs again once the program exists.
* A task that keeps failing with unchanged inputs runs once, then fails from the cache,
  and the build stops with exit status 1 after a pass that runs nothing.

### Phase 8: cache cleanup

Depends on phase 5.

* `kizz cache clean`: a concurrent scan of every recorded path,
  and removal of the entries described in [Cleaning up the cache](#cleaning-up-the-cache).
* `kizz cache reset [path]` and `kizz cache reset --all`, with a confirmation that shows what will be removed, `--yes` to skip it,
  and a refusal to run without a terminal unless `--yes` is given.
* The cache lock for every cache command.

Acceptance, with a temporary cache:

* After a project directory is deleted, `kizz cache clean` removes its entries and keeps every other project's entries.
* A step that depends on a file that has since been deleted is removed,
  and a step that depends on a file that never existed is kept.
* `kizz cache reset` in a directory removes only the entries for tasks under it, and only after confirmation.
* Declining the confirmation changes nothing, and `kizz cache reset --all` empties the cache after confirmation.
* `kizz cache clean` never asks for confirmation.
* Without a terminal, a reset refuses to run unless `--yes` is given, and `--yes` skips the confirmation.
* A cache command started while a build holds the lock waits for it and says what it is waiting for.

### Phase 9: measurement and hardening

Depends on phase 7.

* Tracing overhead and cache-check time, measured on real projects such as one of the Go repositories and `tree-sitter-cddl`.
* Discovery time on large trees.
* A decision, based on the measurements, about whether the tracer needs a fast path.

Acceptance: a written report of the measurements that lists any follow-up work.

### Phase 10: tracer conformance test

Depends on phases 7 and 8.

* `tests/tracer-coverage/` is a fixture project.
  It holds `coverage.c`, the inputs that the program uses, an expectation file and a `kizz.md`.
* In the `kizz.md`, a `coverage-build` task compiles `coverage.c` with `cc`.
  A cached `coverage-test` task runs the program.
* `coverage.c` is plain C that makes every tracked system call, in several variants.
  It checks the result of every call, and calls that only some platforms have are compiled only there.
  It also runs `#!` scripts from the fixture, one of them through an interpreter that is a script itself,
  and one whose interpreter is missing.
* The expectation file lists each path under the task directory that the run must record.
  Each entry gives the path's access kinds, its state, the calls that touch it and its platforms.
* An end-to-end test copies the fixture to a temporary directory and runs `kizz build coverage-build` there.
  It then resets the copy's cache entries with `kizz cache reset` and runs `kizz build coverage-test`.
  It compares the step that `coverage-test` recorded with the expectation file.
* A `coverage-changes` task runs the program in modes that read or run a file and then rewrite it,
  one for each way in which a command first reads a file, and in a mode that writes a file before it reads it.
* A `coverage-incomplete` task runs the program once for each system call that marks a run as incompletely traced,
  and once for each of two numbers that the tracer does not know, 400 and 1,000,000.
* `coverage.c` also binds, connects and sends to Unix sockets, and connects and sends to loopback addresses.
* Another test runs the program through the Linux tracer with the process tree, without a cache.
* A test runs the program with `kizz execute` too, and compares both of its reports with the expectation file.

Acceptance, end to end with the real tracer and a temporary cache:

* The program reports that every call returned what it expected.
* Each expected path for the platform is recorded with exactly its access kinds and state.
* The loader that the program's `PT_INTERP` header names is recorded with the exec kind.
* No other path under the task directory is recorded.
* Each tracked system call has an expected entry that a tracer missing that call would record differently.
* Each step of `coverage-changes` that rewrites a file it read is not cached, and the reason names the file.
* The step that writes its file before it reads it is cached.
* Each step of `coverage-incomplete` is not cached, with a reason that names its system call or number.
* With `kizz build --cache-unknown-syscalls`, the steps of the two numbers are cached and their records list them.
* Each expected connection for the platform is recorded, and no other connection.
* The step's record holds every part of the machine state, with the kernel release that the test reads itself.
* The process tree combines to exactly the run's accesses, holds each child under its parent, and no process for a thread.
* For each expected path, the tree records exactly the outcomes that the entry's sources give each of its kinds.
* Each `coverage-incomplete` call and unknown number appears in the tree as a reason of the program that made it.
* `kizz execute --compact --json` of the program records exactly the expected paths, kinds and outcomes under the task directory.
* Its hierarchical report combines to exactly its compact report.
* For each `coverage-incomplete` call and number, the report of `kizz execute` says that the trace is incomplete and names it.

### Phase 11: fetch interface

Depends on phase 0.

* The crate `kizz-fetch`, with no network dependency.
* Sources parsed by the grammar of [Sources and URLs](#sources-and-urls), with their kind, whether they are immutable,
  their canonical URL, and a display form that redacts a password and, for every scheme other than `git+ssh`, the whole userinfo.
* Telling a remote `load` target from a local one, resolving a relative module path against a source,
  and the destination file name of a source.
* Fragment options and their expansion against a map of the caller environment,
  marking each option that fell back to its built-in default.
* The validation of tree entry paths.
* The validator and revision types; the fetcher trait with `resolve`, `get` and `list`;
  the request context with the cancellation signal and per-request headers; the error classes; the scheme registry;
  and the fake fetcher, a public module for the tests of other crates.

Acceptance, with unit tests:

* Every form of the URL table parses to its parts,
  and `git://host/x.git//p?ref=r` has the canonical URL of `git+https://host/x.git//p?ref=r`.
* The scheme and host are lower-cased, and the path, query and `ref` keep their case.
* URLs that differ only in their fragment have one canonical URL;
  two URLs of a scheme other than `git+ssh` that differ only in userinfo have one canonical URL;
  two `git+ssh` URLs that differ in user name have different canonical URLs;
  and a password never appears in a canonical or displayed URL.
* A missing `ref` on `github` and `git+` URLs, an unknown query parameter,
  a `?` in an `s3` URL and a tree URL on `github` are errors that name the problem;
  the last one names the `git+https://github.com/...` form.
* An `https` or `http` URL whose path ends in `/` parses as one file and has no destination file name.
* A 40-digit and a 64-digit hexadecimal `ref` are immutable, and a tag name and a short hexadecimal string are not.
* Each fragment error and each expansion rule of [Fragment options](#fragment-options) has a test.
* Relative module paths resolve inside a repository and against a URL path, and leaving the repository's root fails.
* Each rejected form of tree entry path is rejected.
* `get` streams a file larger than any internal buffer to its sink in more than one write.
* The fake fetcher answers "unchanged" for the current validator and a new validator otherwise,
  returns scripted failures in their class, and logs every call in order.
* A table pins the error classes: for example 429 and 503 are "no answer", and 404, 410 and 403 are "definite".
* An unknown scheme fails with a message that lists every registered scheme.

### Phase 12: fetch store

Depends on phases 2 and 8.

* Source records and destination records in the store, and a new schema version.
* Content files under `<cache>/fetch/`, written through a temporary file, and the directory of the git repositories,
  as [Fetched content](#fetched-content) says.
* `kizz cache reset --all` also removes `<cache>/fetch/`.
* `kizz cache clean` also removes unreferenced content files, leftover temporary files,
  and destination records whose directory no longer exists.

Acceptance, with a temporary cache:

* Both records round-trip, and equal records encode to equal bytes.
* Writing a source record replaces the one for its URL.
* A prefix scan for a directory returns the destination records in it and below it, and none beside it.
* The content writer returns the BLAKE3 hash, SHA-256 hash and size of the bytes, a failed write leaves no content file,
  the same content written twice is one file, and a file larger than the copy buffer is never held in memory.
* A cache of the previous schema version is refused with the message that names both versions.
* `kizz cache reset --all --yes` leaves no `fetch/` directory.
* `kizz cache clean` removes an unreferenced content file,
  a leftover temporary file and the destination record of a deleted directory, keeps what is still referenced or still exists,
  and reports the counts.

### Phase 13: fetch cache policy

Depends on phases 5, 11 and 12.

* The fetch cache that the engine owns for one build: the scheme registry, the store, the memo, the offline switch,
  the wall clock and the cancellation signal.
  The engine takes the registry and the offline switch from its caller; by default the registry is empty and the build is online.
* One operation that brings a source up to date and says how kizz decided,
  with the rules of [When a source is checked](#when-a-source-is-checked) and [Failure policy](#failure-policy),
  and one that fetches the content of named tree entries that the store does not hold yet.
* Warnings of the `"warn"` policy, collected for the caller to print.

Acceptance, with the fake fetcher, whose call log shows whether a check happened:

* The first use of a mutable source in a build checks upstream, and later uses in the build do not; a new build checks again.
* With `ttl=60`, a check 59 or 60 seconds old is not repeated and one 61 seconds old is; a check time in the future is expired;
  a check that answers "unchanged" renews the time.
* A use with a long `ttl` followed by one with `ttl=0` triggers one check, and a third use reuses its result.
* A full commit ID and a `sha256=` source are never checked once stored, and a `sha256=` mismatch fails and stores nothing.
* Two file sources of one repository and `ref` resolve to one commit in a build, also when the ref moves between them.
* Each policy behaves as specified for "no answer", every policy fails on a "definite" answer,
  and every failure fails without a stored copy.
* Offline, no fetcher call is made, and a source with no stored copy gives the "no stored copy" outcome.
* The next build passes the stored validator to `resolve`.
* After one file of a tree changes upstream, only that file is downloaded.
* A cancelled fetch stores nothing partial and is not remembered as a failed check.
* `kizz-core` depends on `kizz-fetch` and not on `kizz-fetch-net`.

### Phase 14: fetchers

Depends on phase 13.

* The crate `kizz-fetch-net`, with the fetchers for `https` and `http`, `github`, `git+https`, `git+ssh` and `git+file`, and `s3`,
  as [Credentials and transport](#credentials-and-transport) says.
* The binary builds the scheme registry and gives it to the engine.
  No task program can reach a fetcher yet, so nothing a user can reach changes.

Acceptance, against loopback servers and local repositories:

* HTTP: a second check is a conditional request, and 304 answers "unchanged";
  a server without validators is downloaded and compared by hash; the path and query are sent as written;
  headers reach the server and never appear in an error; a chain of 10 redirects is followed, an eleventh fails,
  and https to http is refused; the status codes and connection, name resolution, TLS and timeout failures fall into their classes;
  `SSL_CERT_FILE`, `HTTP_PROXY` and `NO_PROXY` work; a large body reaches the sink in several writes;
  a cancelled transfer ends within 2 seconds; and the number of threads of the process does not change.
* GitHub: a branch resolves to a commit ID and the content is read at that commit; the media types and the token precedence hold;
  a name that is both a tag and a branch resolves to the tag; a rate-limit refusal names its reset time and suggests a token;
  a directory points at the `git+https://github.com/...` form.
* Git: a branch, a tag and a full commit ID resolve; a commit that does not touch the path answers "unchanged";
  a tree lists files with their executable bits, and symbolic links and submodules with their kinds,
  and listing it transfers no blob; one bare, partial repository serves each remote, fetching entries transfers only their blobs,
  and a changed file transfers one blob; the helper runs in a new session with no controlling terminal,
  and its environment and input hold the settings that prevent prompts, with no ssh setting of kizz's;
  a host or user name that begins with `-` is refused before `git` runs;
  a missing `git` gives the message that it is needed only for `git+` URLs; and a cancelled fetch leaves no process behind.
* S3: anonymous requests carry no signature, and a signed request matches a known SigV4 test vector;
  the region and endpoint follow their precedence; a prefix is listed across pages without directory markers;
  the listing digest changes with a key, an ETag or a size; and no profile file is read and no other host contacted.
* S3 with keys and an `http` endpoint: a loopback, private or link-local address, written as an address or reached through a name,
  gets signed requests, sent only to an address that passed the check; any other address, carrier-grade NAT included,
  and a signed request that a proxy would carry are refused before any request,
  with an error that names the variables and holds no secret.
* The registry holds exactly the seven schemes, and no error, validator or revision holds a credential.

### Phase 15: remote modules

Depends on phase 14.

* Remote `load()`, as [Remote modules](#remote-modules) and [Fragment options](#fragment-options) say.
  This is the first phase that changes what a user can reach.
* Module identity is a local absolute path or a canonical URL, also in the stored module hashes and changes,
  which carry a remote module's revision; the schema version rises.
* The notice for a changed remote module, the warning for a variable that fell back, and the warning of `"warn"`.
* The Starlark reference, the environment reference with every variable of [Credentials and transport](#credentials-and-transport),
  and the guide page on fetching, started with remote modules.

Acceptance, with the fake fetcher and end to end:

* A target with a scheme is fetched, local loads work as before, a tree URL fails,
  and no statement of a program runs when one of its loads fails.
* One check per module per build, none within a fresh `ttl`, and none for a stored full commit ID; offline,
  a stored module loads and a missing one fails the task with a message that names the URL.
* A changed module changes the program hash, a fragment value given through a variable does not, and a literal fragment edit does.
* Relative loads stay at the resolved commit of their repository and inherit `ttl` and `on_failure`,
  and leaving the repository's root or a local absolute path fails.
* Errors and tracebacks name the canonical URL and the revision, and never a fragment, a password,
  or a user name of a scheme other than `git+ssh`.
* After a module changes, the notice is printed once although several tasks load it, and each explanation names it.
* Fragment errors fail the task at its load site; a variable without a default that is unset warns once per load site;
  values come only from the caller environment.
* End to end, a module served over `http` by a loopback server builds,
  a second build makes one conditional request and runs nothing, and a change on the server re-runs the task's command;
  a module from a `git+file://` repository loads a sibling.

### Phase 16: fetching a file

Depends on phase 15.

* `fetch()` for single files and its `fetch_result`, as [Fetching a file](#fetching-a-file) says.
* A streaming copy from the content store into the destination, with the write rules of `fs.write`.
* Its reference entry, and the guide's section on fetching a file.

Acceptance, with the fake fetcher and end to end:

* `fetch()` works in a task and while a module loads.
* `to` resolves against the task directory, a trailing `/` keeps the URL's last segment,
  and an existing directory without `/` fails.
* An unchanged fetch writes nothing and keeps the modification time, the task becomes the writer,
  and a deleted or edited destination is restored without a check when none is due.
* `sha256=` and `headers` behave as specified, and no header value appears anywhere.
* Every attribute of `fetch_result` has its stated value on a first fetch, an unchanged one, a reuse in the same build, a fresh one,
  a restore, a reuse after a failure and an unverified offline use.
* `fetch()` creates no step record and moves no step position, and a command that reads the file re-runs only when it changes.
* A fragment on the URL and two sources for one destination file fail.
* End to end, a file from a loopback server feeds a command, a second build is fully cached,
  and a change on the server rewrites the file and re-runs the command.

### Phase 17: mirroring

Depends on phase 16.

* `fetch()` for trees with `match`, the mirror table, the destination record in use, and the overlap checks,
  as [Mirroring a tree](#mirroring-a-tree) says.
* The reference entry for trees, and the guide's section on mirroring.

Acceptance, with the fake fetcher and end to end:

* One test for each cell of the mirror table; a stop writes and deletes nothing and names every offending path.
* The `match` patterns select by the path relative to the tree root, and a missing, empty,
  absolute or `~/` pattern behaves as specified.
* Created directories are removed when their last fetched file goes, and other directories are kept.
* A changed `match` or `ref` continues the mirror, and the overlap errors name both fetches.
* Symbolic links, submodules and bad entry paths fail the task, and so do bad paths in the cache's records;
  executable bits are applied.
* An unchanged tree downloads nothing, and one changed file downloads one file.
* End to end, a subdirectory of a `git+file://` repository is mirrored, a later commit is applied,
  and an untracked file fails the task until the user removes it.

### Phase 18: vendoring

Depends on phase 17.

* `vendor=True` and `.kizz.vendor`, as [Vendoring](#vendoring) says.
* The reference entry for `vendor`, and the guide's section on vendoring.

Acceptance, with the fake fetcher and end to end:

* The first vendoring writes `.kizz.vendor` in its format, and `sha256sum --check .kizz.vendor` succeeds in the destination.
* An unchanged tree, or a moved `ref` that changes no selected file, leaves the file's bytes and modification time unchanged.
* With `vendor=True` the cache holds no destination record, and the file wins over a record that disagrees with it.
* The mirror table holds with the file as the record, and the rules for `.kizz.vendor` itself hold.
* End to end, `kizz run <name>` vendors a tree, and `kizz build` of another target does not rewrite it.
* Kizz's own temporary files that a killed kizz left are removed without a warning,
  and a file that only resembles one stops the mirror.

### Phase 19: working offline

Depends on phase 18.

* `--offline` on `kizz build` and `kizz run`, as [Working offline](#working-offline) says, and not on `kizz execute`.
* The option in the command-line reference, and the guide's section on working offline.

Acceptance, end to end with a loopback server:

* After an online build and with the server stopped, `kizz build --offline` succeeds from the store, makes no connection,
  and ignores `ttl=0`.
* With an empty cache, an existing destination is used with a warning and nothing is recorded, a missing one fails the task,
  and a remote module fails the task.
* A vendored tree offline warns only about mismatches with `.kizz.vendor`.
* The next online build applies the mirror table.
* A command still connects to the network under `--offline`, and its connection is recorded;
  since phase 26 this holds for a command whose `network` allows the connection.
* `kizz execute --offline` is a usage error.

### Phase 20: reset and mirrors

Depends on phase 19.

* `--remove-mirrors` and `--keep-mirrors` on `kizz cache reset`, and the mirror question,
  as [Cleaning up the cache](#cleaning-up-the-cache) says.
* Both options in the command-line reference, and the mirror rules in the caching guide.

Acceptance, with a temporary cache:

* `--keep-mirrors` removes the destination records under the path, keeps source records and content, and leaves the files.
* `--remove-mirrors` deletes exactly the recorded files and the created directories that end up empty,
  lists edited files as changed since fetched, and deletes files before records.
* Without a terminal or with `--yes`, neither flag exits with status 2 and names both; with a terminal,
  "no" to the mirror question removes nothing.
* Both flags together are a usage error, and either flag without an affected mirror changes nothing.
* Vendored directories and single-file fetches are never touched.
* `--all` follows the same rules, and a cache that kizz cannot read as its own refuses `--remove-mirrors`.

### Phase 21: fetch explanations

Depends on phase 20.

* Each task's fetches, remote modules included, recorded with the task, and the schema version rises.
* `kizz why`, `--explain`, the one-line output and the report of `kizz run --output`,
  as [Explaining decisions](#explaining-decisions) and [Observation report fields](#observation-report-fields) say.
* The new report fields in the report reference, and the guide's section on seeing what was fetched.

Acceptance:

* Golden-output tests for each decision, for a file, a tree and a remote module.
* A fetch reused under `"reuse"` or `"warn"` is shown by `kizz why` with its error.
* The one-line output names a fetch that changed files and is silent about an unchanged one, and `--explain` shows every fetch.
* The report holds the fetches in text and JSON, in both forms.
* No output, record or report holds a credential, a header value or a password.
* `kizz cache reset <path>` removes the fetch explanations of the tasks under the path.

### Phase 22: build output

Depends on phase 21.

* The core gives the time of each step, its `last` time, step events,
  the working directory of an unexpected exit and the fields of each failure,
  with no visible change and no change to a stored encoding.
* The line model: statuses, times and the layout of [Output of a build](#output-of-a-build), with golden tests, not yet used.
* `kizz build` prints the progress lines, the `ok:` line and the final line.
* `kizz why <kizz.md>:<line>`, with how each step ended and its stored output.
* Failures are held and printed once, as blocks, when the build ends.
* Warnings are held and printed after the failures, one line per kind.
* No streaming in a build; `--verbose` shows steps and their output; `print()` is held, and `print(..., debug=True)` is not.
* Terminal handling: color, the live status line and the banner.
* `kizz run --quiet` uses the format of a build.
* The machine format: `kizz build --json` and `--output=<file>`, with every field in the reference.
* The guides and the measurements page describe the new output, and every page agrees with this section.

Acceptance:

* Golden-output tests for each kind of line, the failure block, each warning kind and the final line, piped and on a terminal,
  with the example of [Output of a build](#output-of-a-build) as their reference.
* A build that succeeds prints no command output, no `print()` line and no line for a fully cached task without `--verbose`.
* A failure and a warning are printed once, after the progress lines, and the final line is the last line of standard output.
* Piped output holds no escape sequence, no carriage return and no banner.
* Every record type and field of the machine format has a reference entry, which the documentation test checks.
* Exit statuses and stored encodings are unchanged.

### Phase 23: the preload file

Depends on phase 22.

In this order:

1. Reading `.kizz.json`, with the warnings of [Reading](#reading-a-hint-never-a-failure).
2. The merge of the file's edges with the cache's learned order.
3. Writing the file, with preservation and newer formats.
4. The options `--no-preload` and `--no-save-preload` of `kizz build`.
5. The JSON Schema, with a test that the file kizz writes validates against it, and that the schema is valid against its metaschema.

Acceptance: every rule of [Preload file](#preload-file) has a test, and the reference documents the file,
the options and the schema.

### Phase 24: access kinds in explanations, self-written inputs and settling

Depends on phase 23.

In this order:

1. Data: each difference of the cache check holds the access kinds of its observation, each stored changed input holds them,
   a file that was neither read nor run gives one change with its old and new metadata, a type change names both types,
   the stored self-written inputs of a run with whether their content changed, and the schema version rises once for all of it.
2. Rendering: the kinds and the texts of a change in `kizz why`, `--explain`,
   the `--verbose` detail and the one-line reason of `kizz run`,
   as [Access kinds of a changed input](#access-kinds-of-a-changed-input) says.
3. Status: `changed (<counts>)`, counted by summary kind, as [Statuses](#statuses) says.
4. Records: the `input` record of the [machine format](#machine-format)
   and `changed_inputs` of the [observation report](#observation-report-fields), with their reference entries.
5. Self-written inputs: the tracer notes the content before a command's first write of a file it read,
   and a file the command rewrote no longer makes its result uncacheable,
   as [Results that are not cached](#results-that-are-not-cached) says.
6. Settling: unsettled tasks, the early stop and `kizz build --max-passes=N` with its default limits,
   as [Order of execution](#order-of-execution) says.
7. The reference, with the table of what each kind means for excluding a path, and the caching guide.

Acceptance:

* Golden-output tests for every kind, every text of a change and the padding of the kinds.
* An input that the command used several ways lists every kind, in strength order, and its summary kind is the first.
* A probed file with several changed fields lists each, old and new, in the fixed order.
* An input without access kinds shows `unknown` and fails nothing.
* A cache of the previous schema version is refused with the message that names both versions.
* The documentation test requires an entry for every new field.
* Nothing in kizz's output says whether excluding a path is safe.
* A self-written input with the same content leaves a cacheable result and no further pass;
  one with changed content reruns its step once in the next pass; a race stays uncacheable.
* A task that changes its own input on every run fails the build at the end of pass 3, naming the early stop;
  `--max-passes=0` is a usage error, and the limit's failure names `--max-passes`.

### Phase 25: interactive tasks

Depends on phase 24.

In this order:

1. The task option `interactive=true`, with its configuration errors, as [Tasks](#tasks) says.
2. The mark of `kizz list`, as [Interactive tasks](#interactive-tasks) shows.
3. The flag in the step specification, the step key, with a new context version, and the store, with a new schema version.
4. `run(..., interactive = True)` in the runtime and the engine: its errors, the terminal through the untraced runner, no capture,
   the empty result, and that every command of an interactive task is untraced, never cached and recorded,
   as [Interactive commands](#interactive-commands) says.
5. `kizz run` for an interactive task: the refused options, the terminal check, the signals, and the pseudo-terminal tests.
6. The guide and reference pages.

Acceptance: every rule of [Interactive commands](#interactive-commands) and [Interactive tasks](#interactive-tasks) has a test,
and an end-to-end test on a pseudo-terminal types input to an interactive command and sees its output live.

### Phase 26: network policy, default-deny

Depends on phase 25.

In this order:

1. `kizz-trace`: `Protocol`, `NetworkAccess` with `Deny` and `AllowAll`, the network access of a request,
   and `NetworkDenial` on the result and on a program of the process tree.
   Every request still asks for `AllowAll`, so nothing a user can see changes.
2. The Linux tracer under `Deny`: a call with an IP destination is skipped with `EACCES`, the tree is killed,
   and the denial names the call, the address and port and the program; a non-native socket call is a denial.
   `AllowAll` and the untraced runner are unchanged.
3. The engine and the binary: `network = False` asks for `Deny` and `network = True` for `AllowAll`.
   A denial stores no record, cancels the build, gives the `denied` status,
   with its row in the status table of [Statuses](#statuses), `build failed` and exit status 1,
   and the warning for socket connections concerns Unix sockets only.
   From here on, a user sees a command's IP network call with `network` unset stop the build with the denial.
4. The observation report's denial fields, with their reference entries; `kizz run --output` of a denied task shows the denial.
5. Kizz's own build under default-deny: `network = True` only on the commands that actually need the network,
   each with the reason in `kizz.md`.
6. The guide and reference pages of default-deny, with what `untraced` means for it.
7. A test for every default-deny item of the design's test list.

Acceptance:

* A TCP connect and a UDP send to loopback under `network = False` reach nothing, every process of the command is dead,
  and the denial names the address and port.
* A build whose first task is denied starts no later task, ends `build failed` with exit status 1, and stores no record of the run.
* `network = True` builds and records exactly as before, and an untraced command connects without a check.
* A cache hit is neither checked nor denied, and a Unix socket connection still warns and is still cached.
* The step key is the same for `network = False` and `network = True`, and the policy adds no change to the schema.
* `kizz build fix+ci` passes with kizz's own build under default-deny.

### Phase 27: network policy, allow-lists

Depends on phase 26.

In this order:

1. The rule parser and `network` lists in Starlark, with errors at evaluation;
   until item 6 a step with a list runs as strictly as `network = False`.
2. `kizz-resolve`: host names, the resolver trait, DNS server specs and their parser, the parser of `resolv.conf` nameservers,
   and a fake resolver.
3. `kizz-dns`: the hickory resolvers, accepted by the dependency policy.
4. `--dns-server` and `KIZZ_DNS_SERVERS`, additive, with their usage errors and reference entries,
   and a resolver set that is built only when a step first needs it.
   A user sees the option and the variable; a build without lists does not change.
5. The shared name cache with single-flight lookups.
6. The allow-list with its pure matching, `NetworkAccess::Allow`, the activation of each step's list, and the engine wiring:
   an unresolved name fails its step, and a cache hit looks nothing up.
7. The Linux tracer's protocol and port matching through `pidfd_getfd` and `SO_PROTOCOL`, the protocol in every denial,
   and the denial of a socket that cannot be inspected.
   From here on, a user sees a list allow exactly its destinations.
8. The Linux tracer's `getpeername` check after an allowed `connect`.
9. The port 53 allowance for the nameservers of `/etc/resolv.conf`.
10. The glibc `getaddrinfo` UDP probe rule.
11. The observation report's protocol of a connection, never stored.
12. CIDR rules, decided on 2026-12-15: blocks in the rule parser and in the allow-list's matching,
    the probe rule and the port 53 allowance with blocks, and a block never looked up.
13. The TTL-aware name cache, decided on 2026-12-15: each address with its record's TTL from every resolver, a floor of 30 seconds,
    a refetch at half the TTL, the union of unexpired answers, and a list fixed when its command starts.
14. Kizz's own build with allow-lists in place of every `network = True`, as the working demonstration of the principle.
15. The guide and reference pages of allow-lists and DNS servers, with the CDN sentence and the limits.
16. A test for every item of the design's test list.

Acceptance:

* Under a list, an allowed TCP or UDP destination is reached, and a protocol or port mismatch, another address,
  or a `sendmmsg` with one refused destination is denied with the protocol named.
* Two steps with different lists are each denied the other's destination, although the name cache knows both.
* An unresolved name fails its step before the command starts; one resolver failing while another answers resolves the name.
* A name is looked up again at half its TTL and not before,
  a later step's list holds the old and the new addresses while both are unexpired, and a list already activated does not change.
* DNS to the system nameserver on port 53 is allowed under a list, and to another server only with a rule.
* The glibc probe to port 0 or to a rule's port of an allowed address is allowed.
* Changing a list or the DNS servers leaves a cached step cached, the stored record is unchanged,
  and the policy adds no change to the schema.
* `kizz build fix+ci` passes with kizz's own build on allow-lists.

### Phase 28: cache clones

Depends on phase 25.

In this order:

1. The store takes the database directory separately from the cache root.
2. The stamp: a UUIDv7 generator, strictly increasing within a process.
3. Clone creation: reflink, hard link and copy.
4. The clone lock, `clones.lock`, and finding orphaned clones.
5. The journal.
6. Stamps on every value, the generation, and `BuildId` as a UUIDv7 taken at the start of the build; the schema version rises.
7. The step metadata in step records, the re-stamp on a hit, and a restore with a missing output file as a miss;
   the schema version rises again.
8. Delete markers and reset markers.
9. The merge.
10. Finishing a clone, failed merges, and recovery.
11. The compaction check and `meta/last-compacted`.
12. `kizz build` and `kizz run` on clones.
13. `kizz cache clean` and `kizz cache reset` with clones.
14. `kizz cache optimize`.
15. `kizz why` shows the step metadata.
16. Measurement, with `KIZZ_CACHE_TIMINGS`.
17. The guide and reference pages.

Acceptance:

* Two builds on one cache run at the same time, and neither waits for the other's whole run.
* A build after a merged run reuses its results; a run's results are visible to `kizz why` after its merge.
* A clone that a killed run left is merged by the next build or `kizz cache optimize`,
  and deleted unread by `kizz cache clean` and `kizz cache reset`.
* The merge keeps the newest stamp, never splices a record, honors the markers, and gives the same result when applied twice.
* A permanent merge failure drops the clone with a notice; a temporary one leaves it, and the third attempt drops it;
  neither changes the exit status.
* `clean` and `reset` wait for live clones and name their holders; `kizz cache optimize` reports its tables, sizes and time.
* A cache of the previous schema version is refused with the message that names both versions.
* Every new command, option and environment variable has a reference entry, which the documentation test checks.

### Phase 29: DNS interception

Depends on phases 27 and 28.

This phase builds [DNS interception](#dns-interception), decided on 2026-12-16.
No crate version changes, `SCHEMA_VERSION` stays 31 and the step key's context version does not rise:
every new stored field is optional and appended, and a record of the previous kizz still decodes.
DNS is never in the step key and never part of the cache check, and a cache hit opens no endpoint and looks nothing up.

In this order:

1. The Linux tracer writes tracee memory through `/proc/<pid>/mem`,
   with a counted patch for each address of a process and its restore when the last call that shares it returns.
2. The filter and the decoder: stops for `recvfrom` with a source address, `recvmsg` and `recvmmsg`, and their source addresses.
   This step adds the three calls to the tracked-system-call list of [The Linux tracer](#the-linux-tracer).
3. The live allow-list: a `DashMap` for each command, read at each check.
4. `kizz-trace`: the redirect interface of a request and the soft refusals of a result.
5. The Linux tracer redirects a `connect` to port 53, restores it, and checks the peer against the endpoint.
6. The Linux tracer redirects `sendto`, `sendmsg` and `sendmmsg` to port 53, with patches that calls share.
7. The Linux tracer rewrites the source address of a reply back to the original server.
8. `kizz-resolve`: the interception interface, with a question, a verdict, the decider and endpoint factory traits, and fakes.
9. `kizz-dns`: the wire format with `hickory-proto`.
10. `kizz-dns`: the endpoint of one command, over UDP and TCP, IPv4 and IPv6, tested with a fake upstream.
11. `kizz-core`: the answering policy of one command.
12. The fallback through the warm name cache.
13. The engine and the binary: every traced command gets its endpoint, in `kizz build`, `kizz run` and `kizz execute`.
14. The implicit port 53 allowance for the nameservers of `/etc/resolv.conf` is removed.
15. The soft refusal of the `nss-resolve` and `nscd` sockets, with `KIZZ_ALLOW_NSS_RESOLVE` and `KIZZ_ALLOW_NSCD_SOCKETS`.
    Since the decision of 2026-12-18 the variables are removed and the refusal stays for `kizz execute` only; see phase 31.
16. The soft refusal of port 853.
17. The names looked up in the step record, as optional fields, and in `kizz why`.
18. The observation report: names looked up, connection names, denial names and soft refusals.
19. The live output of a build: names looked up under `--verbose`, and the warning for refused lookups.
20. Kizz's own build with plain GitHub names in place of CIDR blocks.
21. The guide and reference pages of DNS interception, with its limits.
22. The test matrix of the design.

Acceptance:

* `getaddrinfo` of glibc, a client that emulates musl with `sendto` and `recvfrom`,
  a client that emulates Go's pure resolver with `connect` and `write` and `read`,
  and TCP DNS all resolve through the command's endpoint.
* Listed, unlisted, alias, SVCB-hint and CNAME names are answered or refused as [DNS interception](#dns-interception) says.
* Under `network = False` every query is answered REFUSED and logged, and the command is not killed.
* Under `network = True` a query is forwarded to an allowed asked server and refused otherwise.
* A resolver bypass to `8.8.8.8:53` is redirected, and port 853 is refused softly.
* The `nss-resolve` and `nscd` sockets are refused softly, and their environment variables turn that off.
  Since the decision of 2026-12-18 the variables no longer exist; see phase 31.
* The source of a reply is rewritten to the original server, the peer check accepts a redirect,
  and an IPv6 nameserver without `::1` is refused softly.
* The report, its JSON fields and `kizz why` show the names looked up.
* The step key does not change, and the schema version stays 31.
* Two parallel builds on one cache, on cache clones, still work.
* `kizz build fix+ci` passes with kizz's own build on plain GitHub names.

### Phase 30: the recorded demo

Depends on phase 29.

1. A runnable `demo` task, untraced and in neither `fix` nor `ci`, documented to run before `kizz run release`.
   It records, at a fixed terminal size with simulated typing and short pauses,
   `kizz build` with a fresh temporary cache and warm Cargo directories, the same build again, `kizz why` of a task,
   and `kizz execute` of a small command, with idle gaps capped near 0.3 seconds, machine-specific paths normalized,
   `--banner` for the first build and `--no-banner` after it.
   It writes an animated SVG through `svg-term` for the README, under `docs/static/`,
   and the `.cast` for the asciinema web player of the documentation site.
   The recording is produced and committed by the user's release flow, never by the gate.

Acceptance:

* The task is listed, runs untraced, and is selected by neither `fix` nor `ci`.
* `kizz build fix+ci` passes without running it.

### Phase 31: the Unix socket policy

Depends on phase 29.

This phase builds the Unix socket policy of the decision of 2026-12-18.
Crate versions stay frozen while phases 31 to 33 are built, and the release as kizz 0.1.1 follows them;
`SCHEMA_VERSION` stays 31 and the step key's context version does not rise.
`sockets` is never in the step key and never part of the cache check.

In this order:

1. `kizz-core`: the `SocketsPolicy` type, its patterns, and the parsing of `run(sockets=...)`.
2. `kizz-trace` and the Linux tracer: the socket access of a request, the soft refusal, and the own-socket rule;
   under a pattern list the tracer resolves each socket path within the thread's root before matching (D-C5.1).
3. The engine: every traced command runs under its step's socket policy; the socket warning goes.
4. The refused sockets in the step record, as an optional field, in `kizz why` and in the reports.
5. The resolver-socket special case and its two environment variables are removed; `kizz execute` keeps the refusal.
6. The standard library: `stdlib/os/linux.star` with `resolver_sockets()` and `ssh_agent_sockets()`.
7. The GitHub helpers pass `sockets=` through, and kizz's release tasks allow the SSH agent.

Acceptance:

* Under `False` and a list, a Unix socket that is not allowed is refused softly and reported, and the command goes on.
* A socket that the command's own tree bound is allowed under every mode.
* `kizz execute` refuses the resolver sockets and records every other Unix socket.
* The step key does not change, and the schema version stays 31.
* `kizz build fix+ci` passes with kizz's own build under the default.

### Phase 32: `stdin` kinds and `fs.file()`

Depends on phase 31.

1. The `file` value type and `fs.file()`.
2. Every path-taking parameter accepts a `file`.
3. `kizz-trace` and the Linux tracer: standard input from bytes or from a file.
4. `run(stdin=...)` accepts text, bytes or a `file`, recorded as an input, with new step-key encodings for bytes and files.
5. `run_result`: the output as bytes.

Acceptance:

* A `stdin` file is opened, not read into memory, recorded as an input, and a missing one fails its step before it starts.
* Every existing step key stays, and a record of kizz 0.1.0 still decodes.

### Phase 33: the inline-shell check

Depends on phase 32.

1. `inline_shell_reason`: accepted, stored, shown, and listed by `kizz why --inline-shell-reasons`.
2. The detection of a shell with an inline script, as a pure function.
3. The best-practices section on steps instead of inline shell scripts.
4. Kizz's own build with no inline shell: `which()` in `build/common.star` on the new `fs.executable()` (CA-18.1).
5. The test fixtures and the documentation examples, rewritten or given reasons.
6. The check is switched on: an inline shell without a reason is an error.
7. The test matrix across phases 31 to 33, and kizz's own build under the defaults.
8. The closing documentation pass.

Acceptance:

* An inline shell without a reason of at least 20 characters fails at task evaluation with a link to the section.
* `kizz build fix+ci` passes with no inline shell in kizz's own build.

### Phase 34: the agent skill

Depends on phase 33.

This phase builds the agent skill of the decision of 2026-12-19.
It ships in the unreleased kizz 0.1.1 and changes no crate version, no schema and no step key; `SCHEMA_VERSION` stays 31,
and only the `kizz` crate changes, with no new dependency.

In this order:

1. The full skill, `crates/kizz/skill/SKILL.md`, with its Apache-2.0 notice and `crates/kizz/skill/LICENSE`,
   embedded and printed by `kizz skill` with the version of the running kizz; the license rule in `AGENTS.md`.
2. `kizz skill --install <dir>` and `--force`, with the stub `crates/kizz/skill/stub.md`,
   written through the `replace()` of `--output`.
3. The page of the site, `docs/content/skill/_index.md`, generated by `build/gen_skill_docs.py` in the task `skill-docs`,
   and ignored and excluded like the standard library pages.
4. The reference entry of `kizz skill` in the command-line reference, the pointer in "Working with AI agents",
   and the section on installing the skill in `README.md`.
5. Kizz's own `.agents/skills/kizz/SKILL.md`, written by `kizz skill --install .agents/skills`, the paragraph of `AGENTS.md`,
   and the test that the committed file equals the stub.
6. The test of what the skill and the stub mention: commands, flags and links to the documentation site.

Acceptance:

* The standard output of `kizz skill` equals the embedded text with the version, and its front matter parses.
* `--install` creates, refuses, overwrites in place with `--force`, and leaves an identical file alone.
* The page of the site ends with exactly the body that `kizz skill` prints.
* Every command, flag and link that the skill mentions exists.
* `kizz build fix+ci` passes, and leaves the skill, the stub and `.agents/skills/kizz/SKILL.md` unchanged.

## Testing

* Each crate has unit tests.
* `kizz-trace-linux` tests trace real processes, so they need `ptrace` and seccomp to be allowed where the tests run.
* `kizz-core` tests use a fake tracer that performs scripted file operations and reports them.
* A fake run that a test builds a report from has every reason, unknown system call and connection of the run in its tree.
* The tracer's bookkeeping of processes has unit tests that replay forks, threads, `exec` calls, exits and reused IDs.
* `kizz-trace-linux` tests run commands in both ways and check their process group, streams and forwarded signals.
  The untraced runner is also tested with a request that keeps the terminal, on a pseudo-terminal that the test opens.
* `kizz-core` tests show that every command of an interactive task reaches only the untraced runner and is never cached.
* Tests repeat an `openat2` with `RESOLVE_IN_ROOT` or `RESOLVE_BENEATH` at once while it fails with `EAGAIN`, up to 100 attempts.
* End-to-end tests run the `kizz` binary on fixture trees with `KIZZ_CACHE_DIR` set to a temporary directory.
* Tests make thread starts fail on purpose, through a test switch that release builds lack, to check the retries and errors.
* An end-to-end test runs `kizz build` and `kizz run` on a task program that overflows the stack under a fixed stack limit.
  It checks the exit status, the message that names the task, that kizz did not abort, and that the lock file is gone.
  It then checks that the next build succeeds.
* A test switch that release builds lack makes kizz fault outside every stack guard, so the test sees kizz die of `SIGSEGV`.
* Explanations have golden-output tests.
* The output of a build has golden-output tests that compare whole output,
  with the example of [Output of a build](#output-of-a-build) as their reference.
  Times are not deterministic: unit tests pin the time format with durations that the test gives,
  and end-to-end tests compare output with the time fields removed by one shared, documented test helper.
* The lines of a build are made by code that takes whether standard output is a terminal, its width and the color policy as values,
  so unit tests pin terminal output without a terminal.
  One end-to-end test runs the binary on a pseudo-terminal that the test opens with `libc`, which the `kizz` crate already uses,
  and no other dependency is added for it.
* End-to-end tests of interactive tasks run `kizz run` on a pseudo-terminal that the test opens itself, the same way:
  one types input to an interactive command and sees its output live, and others check Ctrl-C, a forwarded `SIGTERM`,
  and the terminal check with standard input that is not a terminal.
  No test depends on the standard input, output or error of the test process, because the gate may run without a terminal.
* Clone tests use temporary caches.
  A test that needs reflink passes where the file system lacks it, with a printed notice,
  and the hard-link and copy methods are tested everywhere by naming the method explicitly.
* Merge tests build the clone and canonical sides directly and check every rule of [Cache clones](#cache-clones): the newest stamp,
  ties, markers, whole records, idempotence and a merge stopped part way.
  Reset markers, delete markers and the generation check are tested at the store level by constructing the case directly,
  because the lock order keeps a reset and a live clone apart.
* Merge failures are injected through a test switch that release builds lack; no test depends on file permissions,
  because the gate may run as root.
* Concurrency tests run two `kizz build` processes on one temporary cache, and kill a run to leave an orphaned clone.
* A documentation test requires a reference entry for every Starlark global and every member of `env`, `fs` and `task`.
  It also requires one for every `run()` and `fetch()` parameter and result attribute, task option,
  and environment variable that kizz reads.
  It also requires one for every command and option of the command line, and for every field of the observation report.
  It reads these lists from the code, so a new item without an entry fails it.
* Tests never use the real network.
  `kizz-core` tests use the fake fetcher, a public module of `kizz-fetch`, whose call log shows whether a check happened.
  `kizz-fetch-net` tests and the end-to-end tests of the `kizz` crate use loopback servers that the tests start,
  and local repositories that they create and reach through `git+file://`.
  Like every test that runs the engine, they set `KIZZ_CACHE_DIR` to a temporary directory, and they give each child process,
  the `git` helper included, an explicit environment.
* A test binary of its own shows that the fetchers start no thread while they resolve host names, connect and transfer.
* Tests of the network policy use loopback addresses only and never the machine's resolver configuration.
  `kizz-core` tests use the fake resolver of `kizz-resolve`,
  whose call log shows each lookup and whose answers carry TTLs and can change from one lookup to the next, with the fake clock,
  which they advance instead of waiting for a TTL; `kizz-dns` tests use DNS servers that they start on loopback.
  End-to-end tests with names replace the system resolver configuration through a developer variable of the `KIZZ_TEST_` family.
  `kizz-trace-linux` tests check each rule of [Enforcement in the tracer](#enforcement-in-the-tracer) with real processes,
  and each item of the design's test list has a test.
* Tests of DNS interception, decided on 2026-12-16, start fake upstream DNS servers on loopback and never query a real server.
  The musl and Go cases use clients that emulate them in every environment,
  a raw `sendto` and `recvfrom` client and a `connect` and `write` and `read` client, so no test needs a musl or a Go toolchain.
  In debug builds only, the `PORT` of `KIZZ_TEST_RESOLV_CONF` also replaces port 53 as the upstream port of every forward,
  which is the seam that lets a forward reach a fake server.
  `kizz-core` tests of the answering policy use the fakes of `kizz-resolve` and open no socket.
* A site test builds the documentation site with `zola` into a temporary directory and reads the sidebar of every page.
  It requires a visible link to each command, Starlark global and member that the documentation test reads from the code.
  It also requires a link to every command option and `run()` parameter, inside a group that is closed by default.
  A copy of the site with an added heading shows that a new heading appears in the sidebar without a change to the templates.
  Like the gate's site build, it needs `zola` where the tests run.
* The tracer conformance test of phase 10 needs a C compiler, `cc`, where the tests run.
  Every tracer must pass it: the x86_64 Linux tracer now, and any later one, for aarch64, macOS or Windows.
  Calls that only some platforms have are compiled only there, and their expected entries name those platforms.
  Calls that a kernel may lack because a newer Linux added them are checked only where they are available.
  They are `file_getattr`, `file_setattr`, the `xattrat` calls, `open_tree_attr` and `fchroot`.
  The program first makes each one with arguments that cannot succeed, and a call that returns `ENOSYS` is unavailable.
  `ENOSYS` means that the kernel lacks the call, or that a seccomp filter installed before kizz's own refuses it.
  `file_getattr` and `file_setattr` are also unavailable where the file system of the test's directory does not support them.
  A valid `file_getattr` on the parent of that directory shows this: it fails with `EOPNOTSUPP` or `ENOTTY` there.
  Their expected entries name the call they need, and where it is available they are required like every other entry.
  Where it is unavailable, nothing may be recorded at their paths, and the test prints a notice that names the call.
  A `coverage-incomplete` step whose call is unavailable need not be marked as incompletely traced.
  The `kizz-trace-linux` tests check these calls the same way; every other call is required on every kernel.
  A seccomp filter installed before kizz's own can refuse a call before the tracer sees it, and then the test of that call fails.
  If that call marks a run or is unknown, `KIZZ_TEST_SKIP_BLOCKED_SYSCALLS=1` makes the test skip it with a notice.
  On Linux the tests also need a temporary directory on a file system with `user.` extended attributes and file handles.

## Open questions

None at the moment.
New *Proposed* items will be listed here with the phase that needs the answer.

## Prior art

Kizz belongs to a known family of tracing build systems.
These are the closest:

* [Riker](https://www.usenix.org/conference/atc22/presentation/curtsinger) traces plain build scripts with `ptrace` and seccomp-BPF.
  Its tracer design and system-call coverage are the reference for phase 1.
* [Rattle](https://arxiv.org/abs/2007.12737) runs traced commands speculatively and detects ordering hazards.
  It informs the learned order and the passes.
* [BuildXL's two-phase cache lookup](https://github.com/microsoft/BuildXL/blob/master/Documentation/Wiki/Advanced-Features/Two-Phase-Cache-Lookup.md)
  matches the cache check here: a key built from what is known before running, followed by the recorded inputs.
