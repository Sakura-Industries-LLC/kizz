// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The event loop that follows a traced process tree until all of it has exited.
//!
//! The loop runs on a thread that each run creates only to start and trace its
//! tree. Linux makes that thread the tracer of every process and thread in the
//! tree, and its waits report only its own children and tracees. Its only child is
//! the tree's first process, so every state change it waits for belongs to the
//! tree: no other child of the process, whichever thread started it, is ever
//! collected, signaled or adopted, and tracers on other threads never see each
//! other's events.
//!
//! The tree has ended when the thread has nothing left to wait for. A process or
//! thread whose creation the loop has not seen yet is still a tracee of the thread,
//! so the loop keeps waiting for it, and kills it after the escalation, before it
//! ends.
//!
//! # Cancellation
//!
//! When the request is cancelled, the cancellation watchdog interrupts the tree: it
//! sends `SIGINT` once to every live process. For a grace period the loop then
//! follows the tree as it does without cancellation: it delivers every signal,
//! `SIGINT` included, sends it again to a process whose `exec` dropped it (see
//! "Signals"), records every access, and follows the processes and threads the
//! tree creates, for example from a handler. When the grace period ends with
//! some of the tree still running, the watchdog escalates: it sets the
//! [`Escalation`] flag and sends `SIGKILL` to every live process, and from then on
//! the loop kills each thread at its next stop and each new thread at once.
//!
//! # Signals
//!
//! A thread that is about to receive a signal stops first, and the loop resumes it
//! with the signal. The loop handles such a stop while it is still in place,
//! without collecting it: a collected stop no longer holds the signal, so a thread
//! killed before the loop resumed it would lose the signal, and its process would
//! go on without it. That happens to every other thread of a process when one of
//! them runs `exec`, which kills them, and the process lives on in the new program.
//! A thread killed in a stop that is still in place queues its signal again for its
//! process, so the interrupt that cancellation sends reaches the process even when
//! the thread that took it dies in another thread's `exec`. Event stops and stops
//! at the exit of a system call hold no signal and are collected before the loop
//! handles them: Linux refuses every request for a thread that stopped at an
//! `exec` under an ID it took over until that stop is collected.
//!
//! One more race loses a signal that the loop delivers. Under `ptrace`, a signal
//! that ends a process does not start the process's exit when it is sent, as it
//! does untraced: a thread takes it and stops for the loop, and only once the
//! loop resumes it with the signal does the thread start to end its process. When
//! another thread's `exec` begins in between, after the resumed thread checked for
//! a pending kill and before it started the exit, Linux ends the thread with the
//! status 0 and drops the signal, the `exec` succeeds, and the new program never
//! receives it: the interrupt that cancellation sends would be lost, and the tree
//! killed at the end of the grace period. So when the loop delivers a signal that
//! was sent to the whole process with `kill` by another process, as the watchdog's
//! are, whose default action ends the process, and that the process, as its
//! `/proc` status read at the stop says, neither catches nor ignores, it notes the
//! signal for the process and the thread that takes it. Had the signal taken
//! effect, no `exec` of that process could have succeeded; so at the process's
//! next `exec` event the loop sends the noted signals to it again, by its process
//! ID, before it resumes the thread, and the new program receives them before it
//! runs any instruction. A copy still pending, which a thread killed in its stop
//! queued again, merges with the one sent then, so the program receives each
//! signal once. The notes of a process go when it ends, and when the thread that
//! took a noted signal reaches any later stop, other than an `exec` stop that
//! another thread's `exec` reports under the taker's ID: the thread survived the
//! delivery, so the signal did not end the process and was not dropped, and
//! sending it again would deliver it twice. A signal that a thread was sent alone,
//! one that the kernel raised, which it sends either to the thread alone or, as
//! with `SIGPIPE` and `SIGXFSZ`, as if the receiving process had sent it to
//! itself, a real-time signal, and one that the process catches or ignores are
//! never noted. Nor is a signal whose dispositions cannot be read: the loop sends
//! a signal again only when it knows that the signal would have ended the
//! process, and otherwise risks losing it rather than delivering it twice.
//!
//! A stop signal, such as `SIGSTOP`, or `SIGTSTP` from a terminal's Ctrl-Z, that
//! the loop delivers puts the thread's process into a group stop, which reports
//! the stop once more, with no signal information. The loop resumes a thread from
//! a group stop at once, with no signal, so the process runs on. A tracer that
//! attaches with `PTRACE_TRACEME` cannot keep a group stop and still learn when
//! `SIGCONT` ends it; only `PTRACE_SEIZE` with `PTRACE_LISTEN` can, which would
//! change how every traced process starts. So the limit stands: a Ctrl-Z stops the
//! tracer's process, which keeps the default action of `SIGTSTP`, `SIGTTIN` and
//! `SIGTTOU`, and each traced process then waits at its next stop for the loop,
//! while a stop signal sent to one traced process alone does not keep it stopped.
//!
//! # Forwarded signals
//!
//! Until the request is cancelled, the watchdog also takes the signals that the
//! caller forwards, every few milliseconds, and delivers each once: to the first
//! process until the loop has collected its end, and afterwards to every live
//! process ([`signal_first`]). The live set knows the first process by its
//! identity, not by its ID: a later process of the tree that Linux gives the first
//! process's ID is a live process like any other. The loop then delivers such a
//! signal as any other. A request that the caller forwards nothing to receives no
//! signal from the tracer until it is cancelled.
//!
//! The command's termination is likewise the first process's own end, never the
//! end of a later process under its ID, as the loop's handling of exits says.
//!
//! # Which IDs are signaled
//!
//! Linux gives a released process or thread ID to the next process or thread it
//! creates, so the tracer signals an ID only while it can prove the ID still names
//! a thread of its own tree. Holding a lock cannot prove that for a thread ID: a
//! thread that is not its process's leader and runs `exec` takes over the leader's
//! ID, and the kernel releases its former ID at once, without an exit for the loop
//! to collect and before the loop sees the `exec` event.
//!
//! The loop therefore shares with the cancellation watchdog, in a mutex, the set of
//! live processes of the tree, by process ID, and never the ID of a thread that
//! does not lead its process. A process ID stays with the process while the loop
//! has not collected the leader's exit: Linux keeps an exited leader until every
//! other thread of its process has exited, and an `exec` by another thread hands
//! that thread the same ID. The loop collects a leader's exit only while it holds
//! the mutex, and removes the ID at the same time, so every ID in the set names a
//! process of the tree, and the watchdog's `SIGINT` and `SIGKILL`, which are sent
//! to a whole process, never reach another process.
//!
//! The loop itself signals a thread by its own ID only when the thread cannot run
//! `exec`: it is in a `ptrace` stop that the loop has seen and not resumed, or
//! it was just created and has not run yet.
//! It sends a signal that an `exec` dropped again to the process ID of the thread
//! that ran the `exec`, which is in the live set, while that thread is in its
//! `exec` stop, which it has seen and not resumed.
//!
//! # System calls
//!
//! A tracked system call stops its thread twice. At the seccomp stop before the
//! call runs, the loop decodes the call's paths from the thread, and resumes it
//! with `PTRACE_SYSCALL`, so the thread stops again when the call returns. At that
//! stop the loop reads the result and records the paths in the outcome's accesses.
//! Before it records them, it notes the first-read metadata of each regular file
//! that the call opened for reading or ran, unless the run wrote that path earlier
//! or already noted it (see [`decode::Call::first_reads`]).
//! At the entry, for each path that the call writes and that has a first read and
//! no state before a write yet, the loop also reads the file's metadata and the
//! hash of its content, the content before the write; at the call's exit it notes
//! that state in the first reads, unless the call failed, which wrote nothing. A
//! call that both reads a file first and opens it for writing, such as an open for
//! reading and writing, gets that state at its exit, when the command has not yet
//! written through the descriptor.
//! A call that a signal interrupts reaches that stop too, with `EINTR` or one of the
//! kernel's internal restart errors, and is recorded like a failed call, so a call
//! that returns `EINTR` without restarting keeps its lookup; a call that restarts
//! stops at its entry again and is decoded again.
//! A thread that runs `exec` from a thread that does not lead its process keeps its
//! call under the ID it takes over, and a thread that exits inside a call records
//! the call with its result unknown.
//!
//! A call that the filter stops for because it can make the trace incomplete, one
//! of the untraceable calls of [`filter`], stops its thread once, at its entry: the
//! loop asks [`decode::untraceable`] whether the call with its arguments marks the
//! run, marks it with the process and the call unless it is already marked, and
//! lets the call run. A native call that the tracer does not know stops once too:
//! the loop notes its number, as the filter saw it, and lets it run, so the trace
//! stays complete.
//!
//! A socket call that connects or sends to a destination adds, when it returns,
//! the connections that [`decode::Call::connections`] gives to the outcome.
//!
//! # Network checks
//!
//! The request's [`NetworkAccess`] says which IPv4 and IPv6 network calls the
//! tree may make. With [`NetworkAccess::AllowAll`] the loop only records
//! connections, as above, and makes no extra system call. With
//! [`NetworkAccess::Deny`] and [`NetworkAccess::Allow`], at the seccomp stop of a
//! `connect`, `sendto`, `sendmsg` or `sendmmsg` that names at least one IPv4 or
//! IPv6 destination ([`decode::Call::destinations`]), or whose destination the
//! loop could not read in full, the loop first inspects the call's socket, its
//! first argument: it copies the descriptor into its own process with
//! `pidfd_getfd`, through a process descriptor of the thread's process that it
//! opens once for each process and closes when the process ends, checks that the
//! copy is the thread's own descriptor, and reads the socket's protocol with
//! `SO_PROTOCOL`, so every denial of the call names the protocol when the loop
//! learned it. Then with [`NetworkAccess::Deny`] it denies the call; with
//! [`NetworkAccess::Allow`] it denies the call unless the allow-list allows every
//! destination of it on that protocol ([`kizz_trace::LiveAllowList::allows`],
//! which re-checks once through the list's miss hook, such as the engine's
//! re-read of its warm name cache, before it refuses): for
//! `sendmmsg`, one refused message denies the whole call, and a socket that
//! cannot be inspected is a denial too, with
//! [`DenialReason::UninspectableSocket`]. A UDP `connect` that the list allows
//! only as the probe of glibc's `getaddrinfo` ([`kizz_trace::AllowMatch::Probe`])
//! must leave a socket that sends nothing, so before the call runs the loop shuts
//! the socket down for writing through its copy. The shutdown is permanent: the
//! socket can never send again, even after a later `connect` that a rule allows
//! exactly. A shutdown that fails denies the call, with
//! [`DenialReason::UninspectableSocket`]. An allowed call keeps the copy of its
//! socket until it returns, and closes it then. When an allowed `connect`
//! returns 0 or `EINPROGRESS`, the loop reads the socket's peer on that copy
//! with `SO_PEERNAME`, which names the destination of a TCP connection still in
//! progress too: a peer other than the destination that it allowed,
//! as when another thread rewrote the address after the check, is denied with
//! [`DenialReason::PeerMismatch`] and both addresses, and the tree is killed;
//! `ENOTCONN`, which a socket without a peer answers, and a failed
//! `connect` prove nothing, so the check at the entry stands. A UDP send is
//! checked at its entry only. To deny a call, the loop sets the
//! call number to -1 and the result to `EACCES`, so the kernel skips the call; it
//! notes the first denial of the run with the call, the protocol, the
//! destination, the program and the process, and with the process tree
//! attributes it to the program; then it sets the [`Escalation`] flag and kills
//! the tree at once, as after a cancellation's grace period, so the run's
//! termination is what the kill produced. A Unix socket destination is not
//! governed by [`NetworkAccess`]; it falls under the request's
//! [`SocketAccess`] instead (see "Unix sockets" below), except that a
//! `connect` to one of the request's refused sockets
//! ([`RunRequest::refused_sockets`], which only `kizz execute` fills) is
//! refused softly first, in every mode, and recorded as no connection; `bind`
//! names no destination. A non-native
//! network call, through the 32-bit `int 0x80` interface or x32, whose
//! destination the loop does not read, is denied the same way in both modes,
//! with no protocol and no destination: the denial says that they are unknown
//! and never makes them up.
//! The check fails closed. A governed call whose destination cannot be read in
//! full ([`decode::Call::unread_destination`]: an unreadable or short socket
//! address, message header or `msg_name`, which leaves a message of `sendmmsg`
//! unchecked) is denied, and so is a tracked or non-native call whose registers
//! cannot be read, which may be a network call: both with
//! [`DenialReason::UnreadDestination`] and no destination. A `sendto`,
//! `sendmsg` or `sendmmsg` to an address of the unspecified family
//! (`AF_UNSPEC`) long enough for an IP socket
//! ([`decode::Call::unspecified_family`]), which the kernel sends to as an IPv4
//! or IPv6 address on some IP sockets, is denied with
//! [`DenialReason::UnspecifiedFamily`] and no destination, since the loop does
//! not know the socket's family; `connect` with it disconnects and is allowed.
//! A null address, and one that the kernel rejects without reading it, name
//! nothing.
//! The program of a denial is the one that the process tree attributes the call
//! to, and without the tree the target of the link `/proc/<pid>/exe`.
//!
//! # The redirect of DNS calls
//!
//! When the request has a [`DnsRedirect`] ([`RunRequest::dns`]), the loop
//! redirects, in every mode, each destination at port 53 of any IPv4 or IPv6
//! address, the original server, of a `connect`, `sendto`, `sendmsg` or
//! `sendmmsg` on a UDP or TCP socket, to the loopback endpoint that the redirect
//! gives for the socket's protocol and that server: the socket address of
//! `connect` and `sendto`, the `msg_name` of `sendmsg`, and the `msg_name` of
//! each message of `sendmmsg`. At the call's seccomp stop it inspects the
//! socket, as the checks do, and writes the endpoint's address and port over
//! each such socket address in the thread's memory, with its family and length
//! kept, through the table of patches of [`Patches`], which also writes pages
//! that the command maps read-only; calls that name the same bytes at once
//! share one patch. The redirected destinations then run unchecked by the
//! allow-list, and are not denied in [`NetworkAccess::Deny`]; the call's
//! connections name the original servers. Every other destination of the call
//! is checked as before, and one that is refused denies the whole call. At the
//! call's exit the original bytes are written back, by the last call that
//! shares them; bytes that another thread changed in between deny the call
//! with [`DenialReason::RedirectChanged`] in [`NetworkAccess::Deny`] and
//! [`NetworkAccess::Allow`]. The peer of a `connect` must then be the endpoint,
//! as [`Tree::check_peer`] checks in those modes; a send has no peer, and that
//! comparison is its only check. A destination at an endpoint that the
//! redirect gave counts as redirected: it runs unpatched and undenied. When the
//! redirect gives no endpoint for a destination, or its patch cannot be
//! written, the whole call is refused softly, and every patch that it already
//! made is released: skipped with `ECONNREFUSED`, without a kill, and noted in
//! the outcome's refusals, so that a resolver moves
//! to its next server and a call to port 53 never runs without its redirect. A
//! socket of another protocol, and one that cannot be inspected, are checked as
//! any other call; with [`NetworkAccess::AllowAll`] such a call runs without a
//! redirect. The patches of a process go, unwritten, when it ends or runs
//! `exec`. Without a redirect, nothing of this happens, and with
//! [`NetworkAccess::AllowAll`] a call to any other port than 53 and 853 makes
//! no extra system call.
//!
//! With a redirect, in every mode, a `connect`, `sendto`, `sendmsg` or
//! `sendmmsg` on a UDP or TCP socket with a destination at port 853, of
//! encrypted DNS over TLS or QUIC, is refused softly, as encrypted DNS
//! ([`RefusalKind::EncryptedDns`]): skipped with `ECONNREFUSED`, without a
//! kill, and noted in the outcome's refusals, so that the command falls back to
//! plain DNS, which the loop redirects. The refusal comes before the
//! allow-list, so no rule opens the port, and one such message of `sendmmsg`
//! refuses the whole call. A socket of another protocol, and one that cannot be
//! inspected, are checked as any other call.
//!
//! A call that names a socket address overlapping a patch in flight of its
//! process without being that patch, the same address and length, is refused
//! softly the same way, as memory not written, in every mode and whatever the
//! bytes decode as, before anything else is checked or patched
//! ([`Tree::check_overlap`]); a run with no patch in flight makes no system
//! call for it.
//!
//! Once the run has a UDP endpoint, a `recvfrom`, `recvmsg` or `recvmmsg` waits
//! for its exit too: the loop reads the capacity of each of its source-address
//! buffers at its entry, and at the exit of a call that succeeded, writes over
//! each source address that names a UDP endpoint the address and port of the
//! endpoint's original server, in the same family and within that capacity
//! ([`Tree::rewrite_sources`]), so that a resolver that compares a reply's
//! source with its servers accepts the reply. That write is never restored; a
//! failed one is noted as a soft refusal. Every other source stays as it is,
//! so a connected socket's receives, which name no source or the peer that the
//! program connected to, are untouched unless that peer is an endpoint.
//!
//! # Unix sockets
//!
//! The request's [`SocketAccess`] says which Unix sockets the tree may connect
//! and send to, in every [`NetworkAccess`] mode ([`Tree::check_sockets`]). With
//! [`SocketAccess::AllowAll`] the loop only records the connections, reads no
//! record and examines no file. With [`SocketAccess::Deny`] and
//! [`SocketAccess::Allow`], at the seccomp stop of a `connect`, `sendto`,
//! `sendmsg` or `sendmmsg`, after the check of the refused sockets and before
//! every IPv4 and IPv6 check, each Unix destination of the call
//! ([`decode::Call::connections`]), by its normalized absolute path or its
//! abstract name, must be one of the tree's own sockets, or one that the access
//! allows ([`SocketAccess::allows`]). Otherwise the whole call is refused softly
//! as [`RefusalKind::UnixSocket`]: skipped with `ECONNREFUSED`, without a
//! denial or a kill, noted in the outcome's refusals, and recorded as no
//! connection; for `sendmmsg`, one such message refuses the whole call. The
//! decision comes before the call, so a `connect` to a path where nothing
//! listens, or nothing exists, is refused the same way. An allowed call runs
//! and its connections are recorded as before.
//!
//! With [`SocketAccess::Allow`], a pattern list, the access judges the path
//! that the kernel will reach, never the path as the command gave it: before
//! asking about a destination by path that is not one of the tree's own, the
//! loop opens the path with `openat2`, `O_PATH` and `RESOLVE_IN_ROOT` on the
//! thread's root, `/proc/<tid>/root`, so that every `..` and every symbolic
//! link is resolved, the final component included, an absolute link starts at
//! that root, never at the loop's own, and `..` never leaves it; then reads the
//! opened file's path from `/proc/self/fd` and makes it relative to the root
//! ([`reached_socket`]). A relative destination is absolute already, joined to
//! the thread's working directory as the call was decoded. A path that cannot
//! be resolved, such as a missing component, a directory that cannot be
//! searched, a loop of links or a thread that is gone, is refused softly like
//! one that the access does not allow, never matched as given. The
//! destination keeps the path as given, and carries the resolved one when the
//! two differ ([`Connection::UnixPath`]), in the refusal and in the
//! connections of a call that runs. No path is resolved with
//! [`SocketAccess::Deny`], which allows nothing but the tree's own, for an
//! abstract name, or for `bind`. A link or a directory swapped between the
//! resolution and the kernel's own lookup lets the call reach another socket.
//!
//! A destination that could not be
//! read is not judged here: [`NetworkAccess`] decides it, as above; a relative
//! path whose working directory cannot be read, or names no path, counts as
//! such a destination. `bind`, `listen`, `accept` and `socketpair` are never
//! refused. When the loop cannot write the registers to skip a refused call,
//! the call is denied as [`DenialReason::UninspectableSocket`] and the tree is
//! killed, in every network mode ([`Tree::refuse`]), so a refusal never lets
//! the call run.
//!
//! The tree's own sockets: at the exit of a `bind` that returned 0 in any
//! process of the tree ([`decode::Call::bound`]), the loop asks the kernel
//! which name the socket has, with `getsockname` on a copy of the call's
//! socket that `pidfd_getfd` makes, and records the socket only when that name
//! is the one that the call gave at its entry ([`decode::Call::bound_as`]):
//! a name that another thread wrote over the address in between is not
//! recorded. A record lasts for the rest of the run, also after the process
//! that bound the socket ended: an abstract name by its bytes, with the device
//! and inode numbers of the binding thread's network namespace,
//! `/proc/<tid>/ns/net`, since each network namespace has abstract names of
//! its own; and a path with the device and inode numbers of the socket file,
//! read with `lstat` through the root of the calling thread, `/proc/<tid>/root`,
//! so as the calling process sees the path and without following a final
//! symbolic link, and only when the file is a socket. A later `bind` of the
//! same path replaces its entry, and one that cannot be confirmed, or whose
//! file cannot be read or is not a socket, removes it. A destination is the
//! tree's own when its abstract name is recorded for the network namespace
//! that the connecting thread is in, or when its path is recorded and still
//! names, as the calling thread sees it, a socket file with the recorded
//! numbers; a path that is gone, that is no socket, or that another process
//! bound again, with another inode, and a namespace that cannot be read, are
//! judged by the access like any other. Only a destination whose path or
//! abstract name is recorded makes the loop examine a file.
//!
//! Limits: the file can be replaced between the check and the kernel's own
//! lookup; the loop does not confirm that the file it reads at the exit of a
//! `bind` is the bound socket's, so another socket file hard-linked or renamed
//! over the path between the kernel's `bind` and that exit stop, or a relative
//! `bind` whose thread's working directory another thread changed in between,
//! records that file; an inode number can be used again after the tree's
//! socket is closed and its file removed; an abstract name stays the tree's
//! own for the rest of the run, also after the tree closed its socket; a
//! `bind` without a name, for which the kernel picks an abstract name, and a
//! socket inherited already bound are not recorded. As for IPv4 and IPv6
//! sends, another thread can rewrite a destination between the check and the
//! kernel's copy of it, and a Unix `connect` has no check of its peer
//! afterwards. Under [`NetworkAccess::AllowAll`], a socket call through the
//! 32-bit `int 0x80` or the x32 interface, which the loop only marks as an
//! incomplete trace, and a tracked call whose registers or destination cannot
//! be read, run without a Unix socket check; under the other modes they are
//! denied, as above.
//!
//! # The process tree
//!
//! When the request asks for the process tree, the loop also keeps the
//! bookkeeping of [`Processes`]: it tells it each creation event, each first stop
//! of a thread it did not follow yet, each `exec` event and each exit. At the entry
//! of a tracked call it notes the program that the thread's process runs, and for
//! `execve` and `execveat` it reads the argument vector; at the `exec` event the
//! call's program becomes the one that the call starts. When the call returns, its
//! paths go into the run's accesses exactly as without the tree, and into the
//! observations of that program, each kind with the call's outcome. Connections,
//! unknown system calls and every reason that the trace is incomplete go to the
//! program that the thread's process runs, while the run keeps the first reason
//! only. Without the tree, the loop does none of this.
//!
//! The live set that the loop shares with the cancellation watchdog is locked with
//! `kizz_threads::lock`, never with `Mutex::lock`, which may panic when the calling
//! thread holds the lock ("Kizz never panics"); a set that stays locked is an error
//! of the loop or of the watchdog.
//!
//! # The cleanup of last resort
//!
//! Every process and thread of the tree is a tracee of the tracing thread, with
//! `PTRACE_O_EXITKILL`, so when that thread ends, Linux sends `SIGKILL` to every
//! one of them: also to one in a stop that the loop already collected, which no
//! wait reports again, to one that left the first process's process group or
//! session, and to one whose creation the loop never saw. That needs no live set,
//! no `/proc`, and no process or thread ID, so no signal can reach a process that
//! took over a released ID. So when the loop cannot go on, because a wait, a
//! `ptrace` request or the live set fails, it returns its error, and the tracing
//! thread ends with it, which kills the tree; the tree's pipes then close, the
//! threads that read and feed them end, and the caller collects the first process
//! through its process descriptor. When the watchdog cannot lock the live set to
//! signal the tree, it asks the loop to end, with [`Escalation::end`], which wakes
//! the tracing thread from its wait.

use std::{
    collections::{BTreeMap, BTreeSet, btree_map, btree_set},
    ffi::OsString,
    fs, io, mem,
    net::SocketAddr,
    os::{
        fd::OwnedFd,
        unix::fs::{FileTypeExt, MetadataExt},
    },
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use kizz_trace::{
    AbsolutePath, AccessKind, Accesses, AllowMatch, BeforeWrite, CallKind, Connection,
    DenialReason, DnsRedirect, FileMetadata, FirstReads, IncompleteReason, LiveAllowList,
    NetworkAccess, NetworkDenial, ProcessTree, Protocol, RefusalKind, RunRequest, SocketAccess,
    SoftRefusal, Termination,
};
use libc::{c_int, c_long, c_ulong, pid_t};

use crate::{
    decode, filter,
    patch::{Patches, Release},
    processes::{Creation, Processes, ProgramId},
    sys,
};

/// The port of plain DNS, whose `connect` and send calls the loop redirects to
/// the request's DNS endpoints.
const DNS_PORT: u16 = 53;

/// The port of encrypted DNS, over TLS or QUIC, whose `connect` and send calls
/// the loop refuses softly when the request has a DNS redirect, so that the
/// command falls back to plain DNS.
const ENCRYPTED_DNS_PORT: u16 = 853;

/// The signal of a stop at the exit of a system call, with
/// `PTRACE_O_TRACESYSGOOD`: `SIGTRAP` with the high bit set.
const SYSTEM_CALL_STOP: c_int = libc::SIGTRAP | 0x80;

/// The name of the call in a denial when the loop could not read the registers
/// that would say which call it is.
const UNKNOWN_CALL: &str = "a system call";

/// The mark of a network call that [`Tree::check_network`] denied or refused
/// softly: either way the call does not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Denied;

/// What [`Tree::check_network`] learned of a network call that may run.
#[derive(Debug, Default)]
struct Checked {
    /// The copy of the call's socket, made at its entry, which lives until the
    /// call returns; `None` when the loop did not inspect the socket.
    socket: Option<OwnedFd>,
    /// The socket's protocol, when the loop inspected it.
    protocol: Option<Protocol>,
    /// For a `connect`, the peer that the socket must reach (see
    /// [`Tree::check_peer`]) with the socket's protocol.
    approved: Option<(SocketAddr, Protocol)>,
    /// The patches of the call's destinations that the loop redirected to DNS
    /// endpoints, in the order of the call's destinations.
    redirects: Vec<Redirect>,
}

/// The patch of a destination of a call that the loop redirected to a DNS
/// endpoint, which the call's exit releases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Redirect {
    /// The process whose memory holds the patch, by the ID of the thread that
    /// leads it.
    process: pid_t,
    /// The address of the patched socket address in that memory.
    address: u64,
    /// The original destination, which the call's connection names.
    server: SocketAddr,
    /// The DNS endpoint that the patch names instead.
    endpoint: SocketAddr,
}

/// The IPv4 and IPv6 destinations of a network call, in its order, sorted by
/// what the loop does with each (see [`Tree::sort_destinations`]).
#[derive(Debug, Default)]
struct Sorted {
    /// The destinations at port 53, which the loop redirects.
    servers: Vec<decode::DestinationBytes>,
    /// The destinations at a DNS endpoint whose bytes are a patch in flight,
    /// which another call wrote, each with its original server: the call
    /// shares the patch.
    joins: Vec<(decode::DestinationBytes, SocketAddr)>,
    /// The other destinations at a DNS endpoint, each with its original
    /// server, which count as redirected.
    known: Vec<(SocketAddr, SocketAddr)>,
    /// Every other destination, which the checks govern.
    others: Vec<SocketAddr>,
    /// The process of the calling thread, by the ID of the thread that leads
    /// it, when the call has a destination at port 53 or at a DNS endpoint and
    /// the process could be learned.
    process: Option<pid_t>,
}

/// Skip the system call that the thread `pid` is entering, with the `registers`
/// that the loop read at its seccomp stop, so that it returns the error `errno`
/// without running.
///
/// # Errors
///
/// The error of writing the registers, after which the call would run.
fn skip(
    pid: pid_t,
    mut registers: libc::user_regs_struct,
    errno: c_int,
) -> io::Result<()> {
    // A call number of -1 makes the kernel skip the call, which then returns
    // the value of `rax`.
    registers.orig_rax = c_ulong::MAX;
    registers.rax = u64::from_ne_bytes(i64::from(errno).wrapping_neg().to_ne_bytes());
    sys::set_registers(pid, &registers)
}

/// The live processes of a traced tree, by process ID, which the loop shares with
/// the cancellation watchdog in [`LiveProcesses`]. It never holds the ID of a
/// thread that does not lead its process.
///
/// It also knows the tree's first process by its identity, not by its number:
/// from the time the first process enters the set until the loop collects its end.
/// Linux may then give the first process's ID to a later process of the tree,
/// which enters the set under that ID but is never the first process.
#[derive(Debug, Default)]
pub(crate) struct Live {
    /// The process IDs of the live processes.
    processes: BTreeSet<pid_t>,
    /// The process ID of the first process while the loop has not collected its
    /// end, and `None` before it enters the set and once its end is collected.
    first: Option<pid_t>,
}

impl Live {
    /// Bring the tree's first process, `pid`, into the set, as its first process.
    fn enter_first(
        &mut self,
        pid: pid_t,
    ) {
        self.processes.insert(pid);
        self.first = Some(pid);
    }

    /// Bring the process `pid`, a later process of the tree, into the set; it is
    /// never the first process, even under the first process's former ID.
    fn enter(
        &mut self,
        pid: pid_t,
    ) {
        self.processes.insert(pid);
    }

    /// Note that the loop collected the end of the process `pid`: it leaves the
    /// set, and when it is the first process, the set knows no first process from
    /// now on, so a later process under the same ID is never taken for it.
    fn ended(
        &mut self,
        pid: pid_t,
    ) {
        self.processes.remove(&pid);
        if self.first == Some(pid) {
            self.first = None;
        }
    }

    /// The process ID of the first process, while the loop has not collected its
    /// end.
    const fn first(&self) -> Option<pid_t> {
        self.first
    }

    /// The process IDs of the live processes, in order.
    fn iter(&self) -> btree_set::Iter<'_, pid_t> {
        self.processes.iter()
    }

    /// Forget every process, the first process included, once the loop has
    /// collected every thread of the tree.
    fn clear(&mut self) {
        self.processes.clear();
        self.first = None;
    }

    /// Whether the process `pid` is live.
    fn contains(
        &self,
        pid: pid_t,
    ) -> bool {
        self.processes.contains(&pid)
    }

    /// Whether no process is live.
    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.processes.is_empty()
    }
}

/// The live processes of a traced tree, shared with the cancellation watchdog.
pub(crate) type LiveProcesses = Mutex<Live>;

/// What the live set holds, as a lock error names it.
const LIVE_SET: &str = "the live processes of the traced tree";

/// Lock the live processes, recovering the set if a thread panicked while holding
/// the lock, with `kizz_threads::lock`, never `Mutex::lock`, which may panic when
/// the calling thread holds the lock ("Kizz never panics").
///
/// # Errors
///
/// An error that names the set when it stays locked for
/// [`kizz_threads::LOCK_PATIENCE`].
pub(crate) fn lock(live: &LiveProcesses) -> io::Result<MutexGuard<'_, Live>> {
    lock_within(live, kizz_threads::LOCK_PATIENCE)
}

/// [`lock`], waiting at most `patience` while another holder keeps the set.
///
/// # Errors
///
/// An error that names the set when it stays locked for `patience`.
fn lock_within(
    live: &LiveProcesses,
    patience: Duration,
) -> io::Result<MutexGuard<'_, Live>> {
    kizz_threads::lock_within(live, LIVE_SET, patience).map_err(io::Error::other)
}

/// Whether the grace period after cancellation has ended with some of the tree
/// still running, so the tracer kills the tree, and whether the watchdog asked the
/// tracing thread to end the run. Shared by the event loop and the cancellation
/// watchdog, which sets it.
#[derive(Debug)]
pub(crate) struct Escalation {
    /// Whether the tree is being killed.
    escalated: AtomicBool,
    /// Whether the watchdog asked the tracing thread to end the run.
    ended: AtomicBool,
    /// The tracing thread, which [`Escalation::end`] wakes from its wait.
    tracer: libc::pthread_t,
}

impl Escalation {
    /// A flag that is not set, for the tree that the calling thread traces: the
    /// tree is not being killed. The calling thread becomes one that
    /// [`Escalation::end`] can wake from a wait.
    ///
    /// # Errors
    ///
    /// The error of preparing the calling thread to be woken; without it, the
    /// watchdog could not end a loop that waits.
    pub(crate) fn new() -> io::Result<Self> {
        Ok(Self {
            escalated: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            tracer: sys::prepare_wake()?,
        })
    }

    /// Note that the tree is being killed. Set it before the live processes are
    /// killed, so a process that the loop adds to the live set after they were
    /// killed is killed by the loop.
    pub(crate) fn escalate(&self) {
        self.escalated.store(true, Ordering::SeqCst);
    }

    /// Whether the tree is being killed.
    pub(crate) fn is_escalated(&self) -> bool {
        self.escalated.load(Ordering::SeqCst)
    }

    /// Ask the tracing thread to end the run, for a watchdog that cannot lock the
    /// live set to signal the tree: note it, with the escalation, and wake the
    /// tracing thread from the wait it may be in. The loop then returns at its next
    /// wait, or at once from the one it is in, and the tracing thread ends, which
    /// kills the tree (see the module's "The cleanup of last resort").
    ///
    /// A wake that comes just before the thread starts to wait is not lost: the
    /// wait asks [`Escalation::is_ended`] before it waits. The caller must not
    /// outlive the tracing thread, as the watchdog, which the tracing thread waits
    /// for, does not.
    ///
    /// # Errors
    ///
    /// The error of the wake; the request stays noted.
    pub(crate) fn end(&self) -> io::Result<()> {
        self.escalate();
        self.ended.store(true, Ordering::SeqCst);
        sys::wake(self.tracer)
    }

    /// Whether the watchdog asked the tracing thread to end the run.
    pub(crate) fn is_ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }
}

/// Send `signal` to every live process, waiting at most `patience` for the live
/// set.
///
/// The set stays locked while the signals are sent, so the loop cannot collect the
/// exit of a process in between, and every ID still names a process of the tree.
///
/// # Errors
///
/// The error of a set that stays locked for `patience`, when no signal is sent.
pub(crate) fn signal_all(
    live: &LiveProcesses,
    signal: c_int,
    patience: Duration,
) -> io::Result<()> {
    for &pid in lock_within(live, patience)?.iter() {
        // A process that already exited needs no signal.
        drop(sys::kill(pid, signal));
    }
    Ok(())
}

/// Deliver a forwarded `signal` once: to the tree's first process while the live
/// set knows it, and otherwise to every live process, waiting at most `patience`
/// for the live set.
///
/// The set knows the first process by its identity, from the time it enters the
/// set until the loop collects its end (see [`Live`]), never by an ID that a
/// later process of the tree may hold again: once the first process's end is
/// collected, the signal goes to every live process, also to a later process
/// under the first process's former ID, as to any other.
///
/// The set stays locked while the signal is sent, so, as with [`signal_all`], the
/// loop cannot collect the exit of a process in between, and every ID signaled
/// still names a process of the tree.
///
/// # Errors
///
/// The error of a set that stays locked for `patience`, when no signal is sent.
pub(crate) fn signal_first(
    live: &LiveProcesses,
    signal: c_int,
    patience: Duration,
) -> io::Result<()> {
    let set = lock_within(live, patience)?;
    if let Some(first) = set.first() {
        // A process that already exited needs no signal.
        drop(sys::kill(first, signal));
    } else {
        for &pid in set.iter() {
            drop(sys::kill(pid, signal));
        }
    }
    Ok(())
}

/// Interrupt the tree after cancellation: send `SIGINT` once to every live process,
/// under the rules of [`signal_all`], waiting at most
/// [`kizz_threads::LOCK_PATIENCE`]. The watchdog calls [`signal_all`] with its own
/// patience; the tests that hand an interrupt to the loop by hand call this.
///
/// # Errors
///
/// The error of a set that stays locked, when no signal is sent.
#[cfg(test)]
pub(crate) fn interrupt_all(live: &LiveProcesses) -> io::Result<()> {
    signal_all(live, libc::SIGINT, kizz_threads::LOCK_PATIENCE)
}

/// Send `SIGKILL` to every live process, which kills all of its threads, under the
/// rules of [`signal_all`].
///
/// # Errors
///
/// The error of a set that stays locked, when no signal is sent.
pub(crate) fn kill_all(live: &LiveProcesses) -> io::Result<()> {
    signal_all(live, libc::SIGKILL, kizz_threads::LOCK_PATIENCE)
}

/// Whether a traced thread leads its process, so its ID is the process ID.
///
/// The thread must be one the loop has not resumed since it was created, or one in
/// a `ptrace` stop, so its ID cannot have been released. When the answer cannot be
/// read, the thread is taken not to lead, so the watchdog never signals its ID; the
/// loop still kills it at its next stop after the escalation.
fn leads_its_process(tid: pid_t) -> bool {
    sys::thread_group(tid).is_ok_and(|process| process == tid)
}

/// What the loop observed about a tree that has exited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outcome {
    /// How the first process ended, if the loop saw it end.
    pub termination: Option<Termination>,
    /// Every path the tree touched, with its combined access kinds.
    pub accesses: Accesses,
    /// Why the trace is incomplete, if it is.
    pub incomplete: Option<IncompleteReason>,
    /// The first-read metadata of the regular files the tree read or ran before it
    /// wrote them, and the state of each before the tree's first write of it.
    pub first_reads: FirstReads,
    /// The numbers of the native system calls outside the known table that the
    /// tree made, as the filter saw them.
    pub unknown_system_calls: BTreeSet<u32>,
    /// The connections that the tree made, sorted and without repeats.
    pub connections: BTreeSet<Connection>,
    /// The first network call of the run that the loop denied, if any.
    pub denial: Option<NetworkDenial>,
    /// The process tree, when the request asked for it.
    pub tree: Option<ProcessTree>,
    /// The calls that the loop refused softly, sorted and without repeats.
    pub refusals: BTreeSet<SoftRefusal>,
}

/// A tracked system call that a thread is in, decoded at its entry, until the loop
/// reads its result.
#[derive(Debug)]
struct Pending {
    /// The decoded call.
    call: decode::Call,
    /// With the process tree, the program that the call belongs to: the one that
    /// the thread's process ran at the entry, or the one that a successful `exec`
    /// started.
    caller: Option<ProgramId>,
    /// With the process tree, the argument vector of an `execve` or `execveat`,
    /// read at the entry.
    arguments: Vec<OsString>,
    /// The state, at the entry, of each path that the call writes and that had a
    /// first read and no state before a write yet; noted when the call did not
    /// fail.
    before_writes: Vec<(AbsolutePath, BeforeWrite)>,
    /// In [`NetworkAccess::Allow`], and for a `connect` that the loop
    /// redirected to a DNS endpoint, the copy of the socket of an allowed
    /// network call, made at its entry, which lives until the call returns and
    /// is closed then.
    socket: Option<OwnedFd>,
    /// For an allowed `connect` in [`NetworkAccess::Allow`], the destination
    /// that the loop allowed and the socket's protocol, and for a redirected
    /// `connect`, the DNS endpoint: when the call returns, the socket's peer
    /// must be that address (see [`Tree::check_peer`]).
    approved: Option<(SocketAddr, Protocol)>,
    /// In [`NetworkAccess::Allow`], and for a redirected `connect`, the protocol
    /// of the socket of an allowed network call, which its IPv4 and IPv6
    /// connections carry (see [`Tree::finish`]); `None` otherwise, since the
    /// other modes do not inspect the socket of an allowed call.
    protocol: Option<Protocol>,
    /// The patches of the destinations of a call that the loop redirected to
    /// DNS endpoints, which the call's exit releases (see [`Tree::release`]).
    redirects: Vec<Redirect>,
}

/// A receive call, `recvfrom`, `recvmsg` or `recvmmsg`, that a thread is in
/// while the run has a UDP DNS endpoint, until the loop rewrites at its exit
/// the source addresses that name an endpoint (see [`Tree::rewrite_sources`]).
#[derive(Debug)]
struct Receive {
    /// The call's number, one of [`decode::RECEIVE_CALLS`].
    number: c_long,
    /// The call's arguments, as its entry gave them.
    arguments: decode::Arguments,
    /// The capacity of each source-address buffer of the call, read at its
    /// entry ([`decode::receive_capacities`]): the rewrite writes no byte past
    /// it.
    capacities: Vec<Option<u32>>,
}

/// What the loop knows about one traced thread.
#[derive(Debug)]
struct Tracee {
    /// Whether the thread still has to report the `SIGSTOP` with which every
    /// automatically traced thread starts.
    awaiting_initial_stop: bool,
    /// Whether the loop has seen the event of the thread that created this one.
    /// A new thread can report its first stop, and even its exit, before that
    /// event.
    announced: bool,
    /// The tracked system call the thread is in, until the loop reads its result.
    pending: Option<Pending>,
    /// The receive call the thread is in, until the loop rewrites its source
    /// addresses at its exit.
    receive: Option<Receive>,
}

impl Tracee {
    /// A thread that is in no tracked system call.
    const fn new(
        awaiting_initial_stop: bool,
        announced: bool,
    ) -> Self {
        Self {
            awaiting_initial_stop,
            announced,
            pending: None,
            receive: None,
        }
    }
}

/// The state of the loop.
struct Tree<'a> {
    /// The first process's ID, under which its end is the command's termination.
    root: pid_t,
    /// Whether the loop has handled the first process's own end. Linux may then
    /// give its ID to a later process of the tree, whose end under that ID is
    /// never the command's termination.
    root_ended: bool,
    /// Every traced thread that has not exited.
    tracees: BTreeMap<pid_t, Tracee>,
    /// The threads that exited before the loop saw the event that created them, so
    /// that event, when it arrives, does not follow a thread that is gone.
    exited_unannounced: BTreeSet<pid_t>,
    /// The processes of the threads in `tracees`, by the IDs of the threads that
    /// lead them, shared with the cancellation watchdog.
    live: &'a LiveProcesses,
    /// Whether the grace period after cancellation has ended, so the tree is
    /// being killed.
    escalation: &'a Escalation,
    /// Whether the loop has already killed every live process after the
    /// escalation.
    killed: bool,
    /// What the loop has observed so far.
    outcome: Outcome,
    /// The bookkeeping of the processes and programs, when the request asked for
    /// the process tree.
    processes: Option<Processes>,
    /// Which IPv4 and IPv6 network calls the tree may make.
    network: NetworkAccess,
    /// Where the tree's `connect` and send calls to port 53 go instead of their
    /// original server, or `None` when the request redirects nothing.
    dns: Option<Arc<dyn DnsRedirect>>,
    /// The absolute paths of the Unix sockets to which the loop refuses a
    /// `connect` softly, in every mode ([`RefusalKind::ResolverSocket`]); only
    /// the requests of `kizz execute` hold any.
    refused_sockets: BTreeSet<AbsolutePath>,
    /// Which Unix sockets the tree may connect and send to.
    sockets: SocketAccess,
    /// The Unix socket paths that a process of the tree bound, with the device
    /// and inode numbers of the socket file at the `bind` (see "Unix
    /// sockets").
    own_paths: BTreeMap<AbsolutePath, (u64, u64)>,
    /// The abstract names of the Unix sockets that a process of the tree bound,
    /// each with the device and inode numbers of the network namespace that the
    /// binding thread was in, since each network namespace has its own abstract
    /// names.
    own_names: BTreeSet<((u64, u64), Vec<u8>)>,
    /// The original server of each DNS endpoint that [`Tree::dns`] gave, by the
    /// protocol and the endpoint's address: a call to that address counts as
    /// redirected, and its connection names the server.
    endpoints: BTreeMap<(Protocol, SocketAddr), SocketAddr>,
    /// The patches of redirected destinations in the memory of the tree's
    /// processes, while their calls run; a process's patches go when it ends or
    /// runs `exec`.
    patches: Patches,
    /// The process descriptors of the processes of the tree whose sockets the
    /// loop inspected, by process ID: each is opened at the first network call
    /// that the loop checks in its process, and closed when the process ends.
    handles: BTreeMap<pid_t, OwnedFd>,
    /// The signals that the loop delivered to a process, by process ID, that the
    /// process neither catches nor ignores, whose default action ends it, and that
    /// were sent to the whole process with `kill`, each as a bit set in which
    /// signal N is the bit N - 1. An `exec` event of the process means that Linux
    /// dropped them (see the module's "Signals"), so the loop sends them again
    /// then. A process's entry goes when it ends, when they are sent again, or when
    /// a thread that took one of them stops again ([`Tree::survived`]).
    delivered: BTreeMap<pid_t, u64>,
    /// The process of each thread that took a signal noted in
    /// [`Tree::delivered`], by thread ID.
    noters: BTreeMap<pid_t, pid_t>,
}

/// Whether an error means the thread no longer exists, which happens when it was
/// killed while the loop handled it; its exit arrives later.
fn vanished(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ESRCH)
}

/// Ignore an error that only means the thread vanished.
fn unless_vanished(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if !vanished(&error) => Err(error),
        Ok(()) | Err(_) => Ok(()),
    }
}

/// A thread ID from a `ptrace` event message.
fn message_pid(message: c_ulong) -> io::Result<pid_t> {
    pid_t::try_from(message).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// The highest standard signal; the real-time signals come after it.
const STANDARD_SIGNALS: c_int = 31;

/// The bit of the standard signal `signal` in a set of signals from `/proc`, in
/// which signal N is the bit N - 1, or `None` for a real-time or invalid signal.
fn signal_bit(signal: c_int) -> Option<u64> {
    if !(1..=STANDARD_SIGNALS).contains(&signal) {
        return None;
    }
    let shift = u32::try_from(signal).ok()?.checked_sub(1)?;
    1_u64.checked_shl(shift)
}

/// Whether the default action of the standard signal `signal` ends the process;
/// `SIGKILL`, which never stops a tracee to be delivered, is left out.
const fn ends_by_default(signal: c_int) -> bool {
    matches!(
        signal,
        libc::SIGHUP
            | libc::SIGINT
            | libc::SIGQUIT
            | libc::SIGILL
            | libc::SIGTRAP
            | libc::SIGABRT
            | libc::SIGBUS
            | libc::SIGFPE
            | libc::SIGUSR1
            | libc::SIGSEGV
            | libc::SIGUSR2
            | libc::SIGPIPE
            | libc::SIGALRM
            | libc::SIGTERM
            | libc::SIGSTKFLT
            | libc::SIGXCPU
            | libc::SIGXFSZ
            | libc::SIGVTALRM
            | libc::SIGPROF
            | libc::SIGIO
            | libc::SIGPWR
            | libc::SIGSYS
    )
}

/// The bit of `signal` to note for the process `process` when the loop delivers
/// it with the signal code `code`, sent by the process `sender`, while the
/// process has the dispositions `dispositions`, the signals that it catches and
/// the ones that it ignores ([`sys::signal_dispositions`]), or `None` when the
/// signal is not noted (see the module's "Signals").
///
/// Only a standard signal sent with `kill` (`SI_USER`) by another process, whose
/// default action ends the process and that the process neither catches nor
/// ignores, is noted. A signal sent to one thread has another code, and the
/// kernel sends `SIGPIPE` and `SIGXFSZ` with `SI_USER` and the receiving
/// process's own ID as the sender, to the thread alone. A second copy of a
/// real-time signal would not merge with one still pending. Dispositions that
/// cannot be read note nothing, so a signal that the process may catch or ignore
/// is never delivered twice.
fn note_bit(
    signal: c_int,
    code: c_int,
    sender: pid_t,
    process: pid_t,
    dispositions: io::Result<(u64, u64)>,
) -> Option<u64> {
    let bit = signal_bit(signal)?;
    if code != libc::SI_USER || sender == process || !ends_by_default(signal) {
        return None;
    }
    let (caught, ignored) = dispositions.ok()?;
    ((caught | ignored) & bit == 0).then_some(bit)
}

/// Whether a wait status reports the end of a thread.
fn ended(status: c_int) -> bool {
    libc::WIFEXITED(status) || libc::WIFSIGNALED(status)
}

/// A state change that the loop takes: the thread, and its wait status, or `None`
/// when the change was gone by the time it was collected.
type Change = (pid_t, Option<c_int>);

/// Whether a stop stays in place while the loop handles it: a stop for a signal,
/// either a signal-delivery stop or a group stop, which holds the signal until the
/// loop resumes the thread. A `ptrace` event stop and a stop at the exit of a system
/// call hold none and are collected.
fn stays_in_place(status: c_int) -> bool {
    sys::stop_event(status) == 0 && libc::WSTOPSIG(status) != SYSTEM_CALL_STOP
}

/// Take a change of the thread `pid` that a wait reported: leave a stop for a
/// signal in place, and collect any other change, and return the wait status.
///
/// An exit is collected while the live set is locked. When the thread leads its
/// process, the process has ended and leaves the set at the same time; any other
/// thread's ID was never in the set. When that process is the first process, the
/// set stops knowing it as the first process at the same time, so the watchdog
/// never takes a later process under its ID for it.
fn take(
    live: &LiveProcesses,
    pid: pid_t,
    pending: sys::Pending,
) -> io::Result<Option<c_int>> {
    if let sys::Pending::Stopped(status) = pending
        && stays_in_place(status)
    {
        return Ok(Some(status));
    }
    let mut live = lock(live)?;
    let status = sys::collect(pid)?;
    if let Some(status) = status
        && ended(status)
    {
        live.ended(pid);
    }
    Ok(status)
}

/// Take the next state change of a thread of the tree, or return `None` when the
/// calling thread has nothing left to wait for, which means that every process and
/// thread of the tree has exited and been collected.
///
/// # Errors
///
/// The error of the wait or of the set, or [`sys::stopped_waiting`] once the
/// watchdog asked the tracing thread to end the run, before the wait or during it.
fn next_change(
    live: &LiveProcesses,
    escalation: &Escalation,
) -> io::Result<Option<Change>> {
    let Some((pid, pending)) = sys::wait_pending(&|| escalation.is_ended())? else {
        return Ok(None);
    };
    Ok(Some((pid, take(live, pid, pending)?)))
}

impl<'a> Tree<'a> {
    /// The state of a tree whose first process is `root`, already resumed, which
    /// enters the live set as its first process.
    fn new(
        root: pid_t,
        live: &'a LiveProcesses,
        escalation: &'a Escalation,
    ) -> io::Result<Self> {
        lock(live)?.enter_first(root);
        Ok(Self {
            root,
            root_ended: false,
            tracees: BTreeMap::from([(root, Tracee::new(false, true))]),
            exited_unannounced: BTreeSet::new(),
            live,
            escalation,
            killed: false,
            outcome: Outcome {
                termination: None,
                accesses: Accesses::new(),
                incomplete: None,
                first_reads: FirstReads::new(),
                unknown_system_calls: BTreeSet::new(),
                connections: BTreeSet::new(),
                denial: None,
                tree: None,
                refusals: BTreeSet::new(),
            },
            processes: None,
            network: NetworkAccess::AllowAll,
            dns: None,
            refused_sockets: BTreeSet::new(),
            sockets: SocketAccess::AllowAll,
            own_paths: BTreeMap::new(),
            own_names: BTreeSet::new(),
            endpoints: BTreeMap::new(),
            patches: Patches::default(),
            handles: BTreeMap::new(),
            delivered: BTreeMap::new(),
            noters: BTreeMap::new(),
        })
    }

    /// Keep the bookkeeping of the processes and programs of the tree, whose first
    /// process runs `request`, for the process tree.
    fn keep_processes(
        &mut self,
        request: &RunRequest,
    ) {
        self.processes = Some(Processes::new(
            self.root,
            request.program.clone(),
            request.args.clone(),
        ));
    }

    /// The program that the process of the thread `pid` runs now, with the process
    /// tree.
    fn current(
        &self,
        pid: pid_t,
    ) -> Option<ProgramId> {
        self.processes
            .as_ref()
            .and_then(|processes| processes.current(pid))
    }

    /// Start following a thread, unless it is already followed. A thread that
    /// leads its process brings the process into the live set, never as the first
    /// process, even under the first process's former ID.
    fn adopt(
        &mut self,
        pid: pid_t,
        tracee: Tracee,
        leader: bool,
    ) -> io::Result<()> {
        if let btree_map::Entry::Vacant(entry) = self.tracees.entry(pid) {
            entry.insert(tracee);
            if leader {
                lock(self.live)?.enter(pid);
            }
        }
        Ok(())
    }

    /// Stop following a thread that no longer exists, and return the tracked call
    /// it was in.
    ///
    /// Only the former ID of a thread that ran `exec` disappears this way, and
    /// that thread did not lead its process, so its ID was never in the live set.
    fn forget(
        &mut self,
        pid: pid_t,
    ) -> Option<Pending> {
        self.tracees.remove(&pid).and_then(|tracee| tracee.pending)
    }

    /// Note why the trace is incomplete, unless an earlier reason was noted, and
    /// with the process tree, attribute the reason to `program`, the program that
    /// caused it.
    fn incomplete(
        &mut self,
        program: Option<ProgramId>,
        reason: IncompleteReason,
    ) {
        if let (Some(processes), Some(program)) = (self.processes.as_mut(), program) {
            processes.incomplete(program, reason.clone());
        }
        if self.outcome.incomplete.is_none() {
            self.outcome.incomplete = Some(reason);
        }
    }

    /// Record the paths of a tracked call of the thread `pid` that returned
    /// `result`, or whose result was never seen, with what the kernel loaded to run
    /// the program of an `exec`, and the connections of a socket call; with the
    /// process tree, also attribute them, each kind with the call's outcome, and a
    /// reason that the call makes the trace incomplete, to the program of the call.
    ///
    /// The first-read metadata of the files the call opened for reading or ran is
    /// noted first, while the accesses hold only the calls that returned earlier,
    /// so a write by the call itself does not count as an earlier write. Before
    /// that, unless the call failed, the state that each path it writes had at its
    /// entry is noted as the state before the first write; and a file that the call
    /// both reads first and writes, such as one opened for reading and writing,
    /// gets that state now, before the command can write through the descriptor.
    fn finish(
        &mut self,
        pid: pid_t,
        pending: Pending,
        result: Option<i64>,
    ) {
        let Pending {
            mut call,
            caller,
            before_writes,
            socket,
            protocol,
            ..
        } = pending;
        // The copy of the socket of an allowed network call lives until the
        // call returns, and is closed now.
        drop(socket);
        let thread = sys::Thread(pid);
        call.loaded(result, &thread);
        if !decode::Call::failed(result) {
            for (path, state) in before_writes {
                self.outcome.first_reads.note_before_write(&path, state);
            }
        }
        for (path, metadata) in call.first_reads(result, &thread) {
            let noted = self
                .outcome
                .first_reads
                .note(&path, metadata, &self.outcome.accesses);
            if noted && call.written().any(|written| *written == path) {
                self.outcome.first_reads.note_before_write_at(&path);
            }
        }
        // In `Allow`, the IPv4 and IPv6 connections carry the protocol of the
        // socket that the loop learned at the entry.
        let connections: Vec<_> = call
            .connections(result)
            .into_iter()
            .map(|connection| {
                match connection {
                    Connection::Ip(address, None) => Connection::Ip(address, protocol),
                    other => other,
                }
            })
            .collect();
        if let (Some(processes), Some(caller)) = (self.processes.as_mut(), caller) {
            processes.connect(caller, connections.iter().cloned());
        }
        self.outcome.connections.extend(connections);
        self.note_bound(pid, &call, result);
        let observations = match (self.processes.as_mut(), caller) {
            (Some(processes), Some(caller)) => processes.observations(caller),
            _ => None,
        };
        if let Some(detail) = call.finish_observed(result, &mut self.outcome.accesses, observations)
        {
            self.incomplete(caller, IncompleteReason::Other { detail });
        }
    }

    /// Resume a stopped thread, delivering `signal` unless it is zero. A thread in
    /// a tracked call, or in a receive call whose source addresses the loop may
    /// rewrite, is resumed to the exit of the call.
    fn resume(
        &self,
        pid: pid_t,
        signal: c_int,
    ) -> io::Result<()> {
        let in_call = self
            .tracees
            .get(&pid)
            .is_some_and(|tracee| tracee.pending.is_some() || tracee.receive.is_some());
        unless_vanished(if in_call {
            sys::resume_to_exit(pid, signal)
        } else {
            sys::resume(pid, signal)
        })
    }

    /// Follow the tree until every thread in it has exited and been collected.
    ///
    /// The loop ends only when the calling thread has nothing left to wait for, so
    /// it also waits for threads whose creation it has not seen.
    fn run(&mut self) -> io::Result<()> {
        while let Some((pid, status)) = next_change(self.live, self.escalation)? {
            if let Some(status) = status {
                self.handle(pid, status)?;
            }
        }
        // Every thread has been collected; an ID left behind is one whose
        // disappearance the loop could not read, and must never be signaled.
        self.tracees.clear();
        self.handles.clear();
        self.delivered.clear();
        self.noters.clear();
        lock(self.live)?.clear();
        Ok(())
    }

    /// Handle one wait status of a thread that the loop took.
    fn handle(
        &mut self,
        pid: pid_t,
        status: c_int,
    ) -> io::Result<()> {
        if ended(status) {
            self.exited(pid, status);
            Ok(())
        } else if libc::WIFSTOPPED(status) {
            self.stopped(pid, status)
        } else {
            Ok(())
        }
    }

    /// Handle the exit of a thread.
    ///
    /// The command's termination is the first process's own end, by its identity:
    /// the first exit under the first process's ID that the loop handles, which
    /// Linux reports only once every other thread of that process has exited.
    /// Linux may then give the ID to a later process of the tree, whose end never
    /// sets or replaces the termination, with or without the process tree; with
    /// it, that process keeps its own status, as every process does.
    fn exited(
        &mut self,
        pid: pid_t,
        status: c_int,
    ) {
        let tracee = self.tracees.remove(&pid);
        // The exit of the thread that leads a process, which Linux reports last,
        // ends the process, and its descriptor, the signals noted for it and the
        // patches of its memory go with it. A thread that exits inside a
        // redirected call leaves its patch in place, counted, since another
        // thread's `exec` may already have replaced the memory it named; the
        // process's end or `exec` drops it without writing.
        self.handles.remove(&pid);
        self.patches.forget(pid);
        self.forget_notes(pid);
        self.noters.remove(&pid);
        let announced = tracee.as_ref().is_some_and(|tracee| tracee.announced);
        if !announced {
            self.exited_unannounced.insert(pid);
        }
        if let Some(pending) = tracee.and_then(|tracee| tracee.pending) {
            // The thread ended inside the call, which may have taken effect.
            self.finish(pid, pending, None);
        }
        let first = pid == self.root && !self.root_ended;
        if first {
            self.root_ended = true;
        }
        // Without the process tree, only the first process's status is kept.
        if self.processes.is_none() && !first {
            return;
        }
        let termination = if libc::WIFEXITED(status) {
            Termination::Exited(libc::WEXITSTATUS(status))
        } else {
            Termination::Signaled(libc::WTERMSIG(status))
        };
        if let Some(processes) = self.processes.as_mut() {
            processes.exited(pid, termination);
        }
        if first {
            self.outcome.termination = Some(termination);
        }
    }

    /// Kill the process of a stopped thread after the escalation; the first time,
    /// kill every live process as well.
    ///
    /// The thread is in a stop that the loop has seen and not resumed, so it
    /// cannot have run `exec`, and its ID still names it.
    fn kill(
        &mut self,
        pid: pid_t,
    ) -> io::Result<()> {
        if !self.killed {
            self.killed = true;
            kill_all(self.live)?;
        }
        unless_vanished(sys::kill(pid, libc::SIGKILL))
    }

    /// Handle a `ptrace` stop of a thread.
    fn stopped(
        &mut self,
        pid: pid_t,
        status: c_int,
    ) -> io::Result<()> {
        let signal = libc::WSTOPSIG(status);
        let event = sys::stop_event(status);
        // A new thread or process can report its first stop before the event of
        // the thread that created it. It is stopped, so its ID still names it.
        if !self.tracees.contains_key(&pid) {
            let process = sys::thread_group(pid).ok();
            if let Some(processes) = self.processes.as_mut() {
                processes.first_stop(pid, process);
            }
            self.adopt(pid, Tracee::new(true, false), process == Some(pid))?;
        }
        // The thread survived any signal that the loop delivered to it. An `exec`
        // stop is reported under the ID of the process's leader, which another
        // thread's `exec` may have killed, so its handling decides with the ID of
        // the thread that ran the `exec`.
        if !(signal == libc::SIGTRAP && event == libc::PTRACE_EVENT_EXEC) {
            self.survived(pid);
        }
        if signal == libc::SIGTRAP && event != 0 {
            return self.event_stop(pid, event);
        }
        if self.escalation.is_escalated() {
            return self.kill(pid);
        }
        if signal == SYSTEM_CALL_STOP && event == 0 {
            return self.system_call_exit(pid);
        }
        if let Some(tracee) = self.tracees.get_mut(&pid)
            && tracee.awaiting_initial_stop
            && signal == libc::SIGSTOP
            && event == 0
        {
            tracee.awaiting_initial_stop = false;
            return unless_vanished(sys::resume(pid, 0));
        }
        // The stop is still in place, so a thread that vanished since it stopped,
        // killed by another thread's `exec` for example, queued the signal again
        // for its process, and the request fails without losing it. A thread that
        // took over the ID in its `exec` refuses the request too, until the loop
        // collects its `exec` stop.
        match sys::signal_info(pid) {
            // A signal-delivery stop: deliver the signal, noting it first when an
            // `exec` could drop it.
            Ok(Some(info)) => {
                self.note_delivery(pid, signal, &info)?;
                self.resume(pid, signal)
            },
            // A group stop: let the thread continue, since with `PTRACE_TRACEME`
            // the loop could not learn when `SIGCONT` ends the stop (see the
            // module's "Signals").
            Ok(None) => self.resume(pid, 0),
            Err(error) => unless_vanished(Err(error)),
        }
    }

    /// Note `signal`, which the loop is about to deliver to the thread `pid` in a
    /// signal-delivery stop with the signal information `info`, for its process,
    /// when the process would end at it and an `exec` by another of its threads
    /// could drop it ([`note_bit`]).
    ///
    /// The thread is in a stop, so its ID still names it; when its process cannot
    /// be read, the thread is taken to lead its process if its ID is a live process
    /// ID, and is otherwise gone, and its stop, still in place, queued the signal
    /// again for its process.
    fn note_delivery(
        &mut self,
        pid: pid_t,
        signal: c_int,
        info: &libc::siginfo_t,
    ) -> io::Result<()> {
        if info.si_code != libc::SI_USER {
            return Ok(());
        }
        let process = match sys::thread_group(pid) {
            Ok(process) => process,
            Err(_) if lock(self.live)?.contains(pid) => pid,
            Err(_) => return Ok(()),
        };
        // SAFETY: a signal with `SI_USER` carries the sender's process ID.
        let sender = unsafe { info.si_pid() };
        let Some(bit) = note_bit(
            signal,
            info.si_code,
            sender,
            process,
            sys::signal_dispositions(pid),
        ) else {
            return Ok(());
        };
        *self.delivered.entry(process).or_default() |= bit;
        self.noters.insert(pid, process);
        Ok(())
    }

    /// Forget the notes of the process of the thread `pid`, which reached a stop
    /// after the loop delivered a noted signal to it: the signal did not end the
    /// process, so no `exec` dropped it.
    fn survived(
        &mut self,
        pid: pid_t,
    ) {
        if let Some(process) = self.noters.remove(&pid) {
            self.forget_notes(process);
        }
    }

    /// Forget the signals noted for the process `process`.
    fn forget_notes(
        &mut self,
        process: pid_t,
    ) {
        self.delivered.remove(&process);
        self.noters.retain(|_, noted| *noted != process);
    }

    /// Send again to the process `pid`, whose thread that runs under the process ID
    /// is in its `exec` stop, the signals that the loop delivered to the process
    /// and that the `exec` dropped ([`Tree::note_delivery`]), before the new
    /// program runs, and forget them.
    ///
    /// The thread is in a stop that the loop has seen and not resumed, so the
    /// process ID, which is in the live set, still names the process. A signal that
    /// is still pending, because a thread killed in its stop queued it again,
    /// merges with the one sent now, so the program receives it once.
    fn send_again(
        &mut self,
        pid: pid_t,
    ) -> io::Result<()> {
        let Some(signals) = self.delivered.remove(&pid) else {
            return Ok(());
        };
        self.forget_notes(pid);
        for signal in 1..=STANDARD_SIGNALS {
            if signal_bit(signal).is_some_and(|bit| signals & bit != 0) {
                unless_vanished(sys::kill(pid, signal))?;
            }
        }
        Ok(())
    }

    /// Handle the stop at the exit of a tracked system call: read the result,
    /// record the call's paths, or rewrite the source addresses of a receive
    /// call, and let the thread continue.
    fn system_call_exit(
        &mut self,
        pid: pid_t,
    ) -> io::Result<()> {
        let (pending, receive) = self.tracees.get_mut(&pid).map_or((None, None), |tracee| {
            (tracee.pending.take(), tracee.receive.take())
        });
        // Without the registers the result is unknown, so a call is recorded as
        // one that may or may not have taken effect.
        let result = (pending.is_some() || receive.is_some())
            .then(|| sys::registers(pid).ok())
            .flatten()
            .map(|registers| i64::from_ne_bytes(registers.rax.to_ne_bytes()));
        if let Some(receive) = receive {
            self.rewrite_sources(pid, &receive, result);
        }
        if let Some(mut pending) = pending {
            // A descriptor the call returned names the object it actually opened.
            pending.call.opened(result, &sys::Thread(pid));
            self.release(pid, &pending);
            self.check_peer(pid, &pending, result);
            self.finish(pid, pending, result);
        }
        // A `connect` whose peer was not the allowed destination, or whose
        // redirected destination changed, escalated just now.
        if self.escalation.is_escalated() {
            return self.kill(pid);
        }
        unless_vanished(sys::resume(pid, 0))
    }

    /// Release the patches of a call that the thread `pid` made and that the
    /// loop redirected to DNS endpoints, now that the call returned: the last
    /// call that uses a patch writes the original destination back (see
    /// [`Patches::release`]). When the bytes were no longer the endpoint
    /// address that the loop wrote, as when another thread rewrote them during
    /// the call, the call is denied as [`DenialReason::RedirectChanged`] in
    /// [`NetworkAccess::Deny`] and [`NetworkAccess::Allow`]; with
    /// [`NetworkAccess::AllowAll`] the original is only written back. For a
    /// send, which has no peer, this comparison is the only check. A release
    /// that fails, as for a thread that vanished, changes nothing more.
    fn release(
        &mut self,
        pid: pid_t,
        pending: &Pending,
    ) {
        for redirect in pending.redirects.iter().rev() {
            let released =
                self.patches
                    .release(redirect.process, &sys::Thread(pid), redirect.address);
            if matches!(released, Ok(Release::Restored { changed: true })) && self.checks() {
                let name = pending.call.name();
                let reason = DenialReason::RedirectChanged;
                let protocol = pending.protocol;
                self.report(pid, name, protocol, Some(redirect.server), None, reason);
            }
        }
    }

    /// Check the peer of an allowed `connect` that the thread `pid` made, in
    /// [`NetworkAccess::Allow`], or of a `connect` that the loop redirected to
    /// a DNS endpoint, in [`NetworkAccess::Deny`] and [`NetworkAccess::Allow`],
    /// which returned `result`: when it returned 0 or `EINPROGRESS`, the peer
    /// that [`sys::peer_address`] reads on the copy of its socket, made at the
    /// entry, with `SO_PEERNAME`, which also names the destination of a TCP
    /// connection still in progress, must be the destination that the loop
    /// allowed, or the endpoint ([`kizz_trace::same_peer`]). A peer that differs
    /// is denied as [`DenialReason::PeerMismatch`], with both addresses (see
    /// [`Tree::report`]); a peer that cannot be read, other than with
    /// `ENOTCONN`, or that is not an IPv4 or IPv6 address, is denied as
    /// [`DenialReason::UninspectableSocket`], since the socket may have reached
    /// another destination. With [`NetworkAccess::AllowAll`] nothing is
    /// checked.
    ///
    /// `ENOTCONN`, which a socket without a peer answers, proves no mismatch,
    /// nor does a `connect` that failed otherwise or whose result is unknown:
    /// the check at the entry stands.
    fn check_peer(
        &mut self,
        pid: pid_t,
        pending: &Pending,
        result: Option<i64>,
    ) {
        let (Some(socket), Some((approved, protocol))) = (&pending.socket, pending.approved) else {
            return;
        };
        if !self.checks() {
            return;
        }
        let in_progress = i64::from(libc::EINPROGRESS).wrapping_neg();
        if result != Some(0) && result != Some(in_progress) {
            return;
        }
        let (peer, reason) = match sys::peer_address(socket) {
            Ok(Some(peer)) if kizz_trace::same_peer(approved, peer) => return,
            Ok(Some(peer)) => (Some(peer), DenialReason::PeerMismatch),
            Ok(None) => {
                let detail = "the peer of the socket after `connect` is not an IPv4 or IPv6 \
                              address"
                    .to_owned();
                (None, DenialReason::UninspectableSocket { detail })
            },
            Err(error) if error.raw_os_error() == Some(libc::ENOTCONN) => return,
            Err(error) => {
                let detail =
                    format!("could not read the peer of the socket after `connect`: {error}");
                (None, DenialReason::UninspectableSocket { detail })
            },
        };
        let name = pending.call.name();
        self.report(pid, name, Some(protocol), Some(approved), peer, reason);
    }

    /// Decode the tracked system call a thread is entering at a seccomp stop, and
    /// keep it until the call returns; with the process tree, also note the program
    /// that the thread's process runs, and the argument vector of an `exec`.
    ///
    /// In [`NetworkAccess::Deny`], a call that names an IPv4 or IPv6 destination
    /// is denied instead (see [`Tree::deny`]): for `sendmmsg`, one such
    /// destination among its messages denies the whole call. In
    /// [`NetworkAccess::Allow`], such a call is denied unless the list allows
    /// every destination of it on the protocol of its socket (see
    /// [`Tree::check_network`]). A Unix socket denies nothing. The check fails
    /// closed: a call whose destination could not be read (see
    /// [`decode::Call::unread_destination`]), and a call whose registers could
    /// not be read, which may be any tracked call, network calls included, are
    /// denied too, with [`DenialReason::UnreadDestination`]. So is a send call to
    /// an address of the unspecified family (see
    /// [`decode::Call::unspecified_family`]), with
    /// [`DenialReason::UnspecifiedFamily`]. With [`NetworkAccess::AllowAll`] the
    /// call is only decoded.
    fn system_call_entry(
        &mut self,
        pid: pid_t,
    ) {
        let registers = match sys::registers(pid) {
            Ok(registers) => registers,
            // A thread that vanished makes no call.
            Err(error) if vanished(&error) => return,
            Err(error) => {
                self.unreadable_registers(pid, &error);
                if self.checks() {
                    self.deny(
                        pid,
                        None,
                        UNKNOWN_CALL,
                        None,
                        None,
                        DenialReason::UnreadDestination {
                            detail: format!(
                                "could not read the registers of thread {pid} at a tracked \
                                     system call: {error}"
                            ),
                        },
                    );
                }
                return;
            },
        };
        let thread = sys::Thread(pid);
        let number = c_long::try_from(registers.orig_rax).ok();
        // A receive call makes no pending call: it waits for its exit only to
        // rewrite its source addresses, once the run has a UDP endpoint.
        if let Some(number) = number.filter(|number| decode::RECEIVE_CALLS.contains(number)) {
            self.receive_entry(pid, number, &registers);
            return;
        }
        let Some((number, mut call)) = number.and_then(|number| {
            decode::enter(number, arguments(&registers), &thread).map(|call| (number, call))
        }) else {
            return;
        };
        let Ok(Checked {
            socket,
            protocol,
            approved,
            redirects,
        }) = self.check_network(pid, registers, &mut call)
        else {
            return;
        };
        let (caller, vector) = if self.processes.is_some() {
            (
                self.current(pid),
                decode::argument_vector(number, arguments(&registers), &thread),
            )
        } else {
            (None, Vec::new())
        };
        // The content that the call may overwrite, before it runs.
        let before_writes = call
            .written()
            .filter(|path| self.outcome.first_reads.wants_before_write(path))
            .map(|path| (path.clone(), BeforeWrite::at(path.as_path())))
            .collect();
        let pending = Pending {
            call,
            caller,
            arguments: vector,
            before_writes,
            socket,
            approved,
            protocol,
            redirects,
        };
        let earlier = self
            .tracees
            .get_mut(&pid)
            .and_then(|tracee| tracee.pending.replace(pending));
        if let Some(earlier) = earlier {
            // A call whose exit was never seen; it cannot happen when every stop
            // is handled, and is recorded as one whose result is unknown.
            self.finish(pid, earlier, None);
        }
    }

    /// Whether the loop checks network calls: in [`NetworkAccess::Deny`] and
    /// [`NetworkAccess::Allow`], not in [`NetworkAccess::AllowAll`].
    const fn checks(&self) -> bool {
        !matches!(self.network, NetworkAccess::AllowAll)
    }

    /// Check the network call `call` that the thread `pid` is entering, with the
    /// `registers` that the loop read at its seccomp stop, as the request's
    /// network access says, and deny it (see [`Tree::deny`]) when it is not
    /// allowed, or redirect its destinations at port 53 to DNS endpoints (see
    /// [`Tree::redirect`]): return `Err` for a call that was denied or refused
    /// softly, and otherwise, in [`NetworkAccess::Allow`] and for a redirected
    /// call, the copy of the call's socket, which lives until the call returns,
    /// with the socket's protocol, the peer that a `connect` must reach, and
    /// the patches of the redirect.
    ///
    /// A call that names no IPv4 or IPv6 destination, and whose destination and
    /// family are known, is not governed and makes no extra system call; nor
    /// does any call in [`NetworkAccess::AllowAll`], except one with a
    /// destination at port 53 or 853, or whose destination bytes are a patch
    /// in flight that it shares, when the request has a [`DnsRedirect`]. A
    /// governed call's socket is inspected first (see [`Tree::inspect`]), so
    /// that every denial of it names the socket's protocol when the loop learned
    /// it. Then, when the request has a [`DnsRedirect`], in every mode, on a UDP
    /// or TCP socket, a call with a destination at port 853 is refused softly
    /// before any check (see [`Tree::check_encrypted_dns`]); otherwise each
    /// destination of a `connect`, `sendto`, `sendmsg` or
    /// `sendmmsg` at port 53 is redirected, and each one at a DNS endpoint that
    /// the redirect gave counts as redirected already: these run, the call's
    /// connections name the original servers, and the peer of a `connect` must
    /// be the endpoint. A send has no peer: the comparison of its patches at
    /// their release is its only check. Every other destination of the call
    /// falls under the checks below, and a refused one denies the whole call
    /// before anything is patched. A socket of another protocol, and one that
    /// could not be inspected, have all their destinations checked; with
    /// [`NetworkAccess::AllowAll`] such a call runs without a redirect. The
    /// checks:
    ///
    /// * In [`NetworkAccess::Deny`], the first IPv4 or IPv6 destination is denied as
    ///   [`DenialReason::NotAllowed`]; a destination that could not be read as
    ///   [`DenialReason::UnreadDestination`]; the unspecified family as
    ///   [`DenialReason::UnspecifiedFamily`].
    /// * In [`NetworkAccess::Allow`], a destination that could not be read and the
    ///   unspecified family are denied first, the same way; then a socket that could not
    ///   be inspected is denied as [`DenialReason::UninspectableSocket`], with the first
    ///   destination; then the first destination that
    ///   [`kizz_trace::LiveAllowList::allows`] refuses on the socket's protocol is denied
    ///   as [`DenialReason::NotAllowed`]: for `sendmmsg`, one refused message denies the
    ///   whole call. A UDP `connect` allowed only as glibc's probe
    ///   ([`kizz_trace::AllowMatch::Probe`]) has its socket shut down for writing, for
    ///   good, before it runs; a failed shutdown is denied as
    ///   [`DenialReason::UninspectableSocket`].
    ///
    /// Before all of this, in every mode, a call that names a socket address
    /// that overlaps a patch in flight without being it is refused softly (see
    /// [`Tree::check_overlap`]), so that the policy never judges bytes that the
    /// loop wrote, and no patch of the call is made; then a `connect` to one of
    /// the request's refused sockets (see [`Tree::check_resolver_socket`]), and
    /// a call to a Unix socket that the request's [`SocketAccess`] does not
    /// allow and that is not the tree's own (see [`Tree::check_sockets`]), are
    /// refused softly.
    fn check_network(
        &mut self,
        pid: pid_t,
        registers: libc::user_regs_struct,
        call: &mut decode::Call,
    ) -> Result<Checked, Denied> {
        self.check_overlap(pid, registers, call)?;
        self.check_resolver_socket(pid, registers, call)?;
        self.check_sockets(pid, registers, call)?;
        let first = call.destinations().next();
        let unread = call.unread_destination().is_some();
        let unspecified = call.unspecified_family();
        let connect = call.name() == "connect";
        let checks = self.checks();
        // A call with a destination at port 53 or 853, at a DNS endpoint under
        // the checks, or whose bytes are a patch in flight, which the loop
        // redirects, refuses, or counts as redirected. Only a destination at
        // port 53 or 853 makes a system call more in
        // [`NetworkAccess::AllowAll`], unless the call shares a patch.
        let dns = self.dns.is_some()
            && call.destination_bytes().iter().any(|original| {
                let destination = original.destination;
                matches!(destination.port(), DNS_PORT | ENCRYPTED_DNS_PORT)
                    || (checks
                        && self
                            .endpoints
                            .keys()
                            .any(|(_, endpoint)| *endpoint == destination))
                    || self
                        .patches
                        .holds_anywhere(original.address, &original.bytes)
            });
        if (!checks && !dns) || (first.is_none() && !unread && !unspecified) {
            return Ok(Checked::default());
        }
        // A governed call is a `connect`, `sendto`, `sendmsg` or `sendmmsg`,
        // whose first argument is the socket; the kernel reads it as an `int`.
        let fd = c_int::from_ne_bytes(
            u32::try_from(registers.rdi & u64::from(u32::MAX))
                .unwrap_or_default()
                .to_ne_bytes(),
        );
        let inspected = self.inspect(pid, fd);
        // The protocol of a socket whose DNS destinations the loop redirects.
        let redirecting = match &inspected {
            Ok((_, protocol)) if dns && matches!(protocol, Protocol::Tcp | Protocol::Udp) => {
                Some(*protocol)
            },
            Ok(_) | Err(_) => None,
        };
        if let Some(protocol) = redirecting {
            self.check_encrypted_dns(pid, registers, call, protocol)?;
        }
        let sorted = self.sort_destinations(pid, call, redirecting);
        if checks {
            self.check_others(pid, registers, call, &sorted.others, (fd, &inspected))?;
        }
        let Ok((socket, protocol)) = inspected else {
            return Ok(Checked::default());
        };
        let handled =
            !sorted.servers.is_empty() || !sorted.joins.is_empty() || !sorted.known.is_empty();
        if !handled && !matches!(self.network, NetworkAccess::Allow(_)) {
            return Ok(Checked::default());
        }
        let redirects = self.redirect(pid, registers, call, protocol, &sorted)?;
        for (endpoint, server) in sorted.known {
            call.name_server(endpoint, server);
        }
        for (original, server) in sorted.joins {
            call.name_server(original.destination, server);
        }
        // Only a `connect` gives its socket a peer: the endpoint of a redirect,
        // or the one destination that the checks allowed.
        let approved = connect
            .then(|| {
                redirects
                    .first()
                    .map(|redirect| redirect.endpoint)
                    .or(first)
            })
            .flatten()
            .map(|destination| (destination, protocol));
        Ok(Checked {
            socket: Some(socket),
            protocol: Some(protocol),
            approved,
            redirects,
        })
    }

    /// Refuse softly the network call `call` that the thread `pid` is entering,
    /// with the `registers` that the loop read at its seccomp stop, on a socket
    /// of `protocol`, UDP or TCP, whose DNS destinations the loop redirects,
    /// when one of its IPv4 or IPv6 destinations is at port 853, of encrypted
    /// DNS, in every mode, with [`RefusalKind::EncryptedDns`] (see
    /// [`Tree::refuse`]): the call is skipped with `ECONNREFUSED`, nothing is
    /// killed, and the command falls back to plain DNS. This comes before the
    /// allow-list, so no rule opens the port; for `sendmmsg`, one such message
    /// refuses the whole call. Return `Err` for a refused call.
    fn check_encrypted_dns(
        &mut self,
        pid: pid_t,
        registers: libc::user_regs_struct,
        call: &decode::Call,
        protocol: Protocol,
    ) -> Result<(), Denied> {
        let Some(destination) = call
            .destinations()
            .find(|destination| destination.port() == ENCRYPTED_DNS_PORT)
        else {
            return Ok(());
        };
        let name = call.name();
        let target = Connection::Ip(destination, Some(protocol));
        self.refuse(pid, registers, name, RefusalKind::EncryptedDns, target);
        Err(Denied)
    }

    /// Refuse softly the network call `call` that the thread `pid` is entering,
    /// with the `registers` that the loop read at its seccomp stop, when one of
    /// the socket addresses that it names overlaps a patch in flight of the
    /// thread's process without being it ([`Patches::overlapped`]): the
    /// destination of `connect` and `sendto`, the `msg_name` of `sendmsg` and
    /// each `msg_name` of `sendmmsg`, each with the length that the call gives
    /// ([`named_ranges`]), in every mode and whatever the bytes decode as. The
    /// whole call is refused with [`RefusalKind::MemoryNotWritten`] (see
    /// [`Tree::refuse`]), and named by the destination as it decodes, when it is
    /// an IPv4 or IPv6 address, and otherwise by the original server of the
    /// overlapped patch. Return `Err` for a refused call.
    ///
    /// A destination with the address and the length of a patch is that patch,
    /// which [`Tree::redirect`] joins or refuses as before. A run with no patch
    /// in flight makes no system call here, and the thread's process is read
    /// only when a range overlaps a patch of some process.
    fn check_overlap(
        &mut self,
        pid: pid_t,
        registers: libc::user_regs_struct,
        call: &decode::Call,
    ) -> Result<(), Denied> {
        if self.patches.is_empty() {
            return Ok(());
        }
        let ranges = named_ranges(call.name(), &registers, &sys::Thread(pid));
        if !ranges
            .iter()
            .any(|&(address, length)| self.patches.overlapped_anywhere(address, length))
        {
            return Ok(());
        }
        // A process that cannot be read is taken to be the one whose patch the
        // range overlaps, so the call never runs over a patch.
        let process = sys::thread_group(pid).ok();
        let overlapped = ranges.iter().find_map(|&(address, length)| {
            match process {
                Some(process) => {
                    self.patches
                        .overlapped(process, address, length)
                        .map(|(_, original)| (address, ip_socket_address(original)))
                },
                None => {
                    self.patches
                        .overlapped_anywhere(address, length)
                        .then_some((address, None))
                },
            }
        });
        let Some((address, server)) = overlapped else {
            return Ok(());
        };
        let named = call
            .destination_bytes()
            .iter()
            .find(|original| original.address == address)
            .map(|original| original.destination)
            .or(server)
            // A patch is only ever made over an IPv4 or IPv6 address to port
            // 53, so this names nothing that the loop could have known better.
            .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], DNS_PORT)));
        let name = call.name();
        let target = Connection::Ip(named, None);
        self.refuse(pid, registers, name, RefusalKind::MemoryNotWritten, target);
        Err(Denied)
    }

    /// Refuse softly the `connect` `call` that the thread `pid` is entering,
    /// with the `registers` that the loop read at its seccomp stop, when it
    /// names a Unix socket whose recorded absolute path is one of the request's
    /// refused sockets, in every mode, with [`RefusalKind::ResolverSocket`]
    /// (see [`Tree::refuse`]): the call is skipped with `ECONNREFUSED`, nothing
    /// is killed, and no connection is recorded. Return `Err` for a refused
    /// call. A request with no refused socket, as every request of a build and
    /// of `kizz run` is, makes this check nothing.
    fn check_resolver_socket(
        &mut self,
        pid: pid_t,
        registers: libc::user_regs_struct,
        call: &decode::Call,
    ) -> Result<(), Denied> {
        if self.refused_sockets.is_empty() || call.name() != "connect" {
            return Ok(());
        }
        let refused = call.connections(None).into_iter().find(|connection| {
            matches!(connection, Connection::UnixPath(path, _) if self.refused_sockets.contains(path))
        });
        let Some(target) = refused else {
            return Ok(());
        };
        let name = call.name();
        self.refuse(pid, registers, name, RefusalKind::ResolverSocket, target);
        Err(Denied)
    }

    /// Refuse softly the `connect`, `sendto`, `sendmsg` or `sendmmsg` `call`
    /// that the thread `pid` is entering, with the `registers` that the loop
    /// read at its seccomp stop, when one of its Unix destinations, by path or
    /// abstract name, is neither one of the tree's own sockets (see
    /// [`Tree::own_socket`]) nor allowed by the request's [`SocketAccess`], in
    /// every network mode, with [`RefusalKind::UnixSocket`] and that
    /// destination (see [`Tree::refuse`]): the call is skipped with
    /// `ECONNREFUSED`, nothing is denied or killed, and no connection is
    /// recorded. For `sendmmsg`, one such message refuses the whole call.
    /// Return `Err` for a refused call. With [`SocketAccess::AllowAll`] this
    /// check is nothing and makes no system call.
    ///
    /// With [`SocketAccess::Allow`], a destination by path that is not one of
    /// the tree's own is resolved first to the path that the kernel will reach
    /// (see [`reached_socket`]), and the policy judges that path alone, never the
    /// path as given. A path that cannot be resolved, such as a missing one, a
    /// loop of links or that of a thread that is gone, is refused, and never
    /// matched as given. The destination keeps the path as given, and carries
    /// the resolved one when the two differ, in the refusal and, for a call
    /// that runs, in its connections. No path is resolved with
    /// [`SocketAccess::Deny`], for an abstract name, or for `bind`.
    fn check_sockets(
        &mut self,
        pid: pid_t,
        registers: libc::user_regs_struct,
        call: &mut decode::Call,
    ) -> Result<(), Denied> {
        if matches!(self.sockets, SocketAccess::AllowAll)
            || !matches!(call.name(), "connect" | "sendto" | "sendmsg" | "sendmmsg")
        {
            return Ok(());
        }
        let listed = matches!(self.sockets, SocketAccess::Allow(_));
        let mut resolved = Vec::new();
        let mut refused = None;
        for connection in call.connections(None) {
            if matches!(connection, Connection::Ip(..)) || self.own_socket(pid, &connection) {
                continue;
            }
            let (allowed, target) = match connection {
                Connection::UnixPath(given, _) if listed => {
                    match reached_socket(pid, &given) {
                        Ok(reached) => {
                            let allowed = self
                                .sockets
                                .allows(&Connection::UnixPath(reached.clone(), None));
                            let reached = (reached != given).then_some(reached);
                            if let Some(reached) = &reached {
                                resolved.push((given.clone(), reached.clone()));
                            }
                            (allowed, Connection::UnixPath(given, reached))
                        },
                        Err(_) => (false, Connection::UnixPath(given, None)),
                    }
                },
                other => (self.sockets.allows(&other), other),
            };
            if !allowed {
                refused = Some(target);
                break;
            }
        }
        if let Some(target) = refused {
            let name = call.name();
            self.refuse(pid, registers, name, RefusalKind::UnixSocket, target);
            return Err(Denied);
        }
        for (given, reached) in &resolved {
            call.resolved_as(given, reached);
        }
        Ok(())
    }

    /// Whether the Unix socket `socket` is one of the tree's own, as the thread
    /// `pid` sees it: an abstract name that a process of the tree bound in the
    /// network namespace that the thread is in now, or a path that one bound
    /// and that still names a socket file with the device and inode numbers
    /// that the loop recorded at the `bind`. A namespace or file that cannot be
    /// read makes nothing the tree's own. Only a recorded path, or a recorded
    /// abstract name, makes a system call.
    fn own_socket(
        &self,
        pid: pid_t,
        socket: &Connection,
    ) -> bool {
        match socket {
            Connection::UnixAbstract(name) => {
                own_abstract(&self.own_names, name, || network_namespace(pid))
            },
            Connection::UnixPath(path, _) => {
                self.own_paths.get(path).is_some_and(|recorded| {
                    socket_file(pid, path).is_ok_and(|identity| identity == *recorded)
                })
            },
            Connection::Ip(..) => false,
        }
    }

    /// Record the Unix socket that `call` of the thread `pid` bound, when it is
    /// a `bind` that returned 0 (`result`), as one of the tree's own (see
    /// [`Tree::own_socket`]), once the kernel confirms the name: the loop copies
    /// the call's socket with `pidfd_getfd` ([`Tree::inspect`]) and records only
    /// when `getsockname` of the copy gives the name that the call gave at its
    /// entry ([`decode::Call::bound_as`]), so a name that another thread wrote
    /// over the address after the loop read it is not recorded. An abstract
    /// name is recorded with the network namespace of the thread; a path with
    /// the device and inode numbers of its file, as the thread sees it, which
    /// must be a socket, in place of an earlier entry. Whatever cannot be
    /// confirmed or read records nothing, and a path loses its earlier entry.
    /// With [`SocketAccess::AllowAll`] nothing is recorded or read.
    fn note_bound(
        &mut self,
        pid: pid_t,
        call: &decode::Call,
        result: Option<i64>,
    ) {
        if matches!(self.sockets, SocketAccess::AllowAll) {
            return;
        }
        let Some(bound) = call.bound(result).cloned() else {
            return;
        };
        let confirmed = self
            .inspect(pid, call.bound_socket())
            .is_ok_and(|(copy, _)| sys::local_name(&copy).is_ok_and(|name| call.bound_as(&name)));
        match bound {
            Connection::UnixAbstract(name) => {
                if confirmed && let Ok(namespace) = network_namespace(pid) {
                    self.own_names.insert((namespace, name));
                }
            },
            Connection::UnixPath(path, _) => {
                match socket_file(pid, &path) {
                    Ok(identity) if confirmed => {
                        self.own_paths.insert(path, identity);
                    },
                    _ => {
                        self.own_paths.remove(&path);
                    },
                }
            },
            Connection::Ip(..) => {},
        }
    }

    /// Whether a receive call waits for its exit, so that the loop can rewrite
    /// its source addresses: once the run has a UDP endpoint.
    fn awaits_receives(&self) -> bool {
        self.endpoints
            .keys()
            .any(|(protocol, _)| matches!(protocol, Protocol::Udp))
    }

    /// The original server of the UDP endpoint at `source`, an IPv4 address or
    /// the same address mapped into IPv6, or `None` when `source` is no UDP
    /// endpoint of the run.
    fn udp_server(
        &self,
        source: SocketAddr,
    ) -> Option<SocketAddr> {
        self.endpoints
            .iter()
            .find(|((protocol, endpoint), _)| {
                matches!(protocol, Protocol::Udp)
                    && endpoint.port() == source.port()
                    && endpoint.ip().to_canonical() == source.ip().to_canonical()
            })
            .map(|(_, server)| *server)
    }

    /// Handle the entry of the receive call `number` of the thread `pid`, with
    /// the `registers` that the loop read at its seccomp stop: once the run has
    /// a UDP endpoint, read the capacity of each of its source-address buffers
    /// and keep the call, so that the thread stops at its exit; before that,
    /// the call asks for no exit stop.
    fn receive_entry(
        &mut self,
        pid: pid_t,
        number: c_long,
        registers: &libc::user_regs_struct,
    ) {
        if !self.awaits_receives() {
            return;
        }
        let arguments = arguments(registers);
        let capacities = decode::receive_capacities(number, arguments, &sys::Thread(pid));
        if let Some(tracee) = self.tracees.get_mut(&pid) {
            tracee.receive = Some(Receive {
                number,
                arguments,
                capacities,
            });
        }
    }

    /// Rewrite the source addresses of the receive call `receive` of the thread
    /// `pid`, which returned `result`: when it succeeded, each source address
    /// that [`decode::received_sources`] gives and that is a UDP endpoint of
    /// the run ([`Tree::udp_server`]) gets the address and port of the
    /// endpoint's original server, in the family of the source address, over
    /// the bytes that the kernel wrote there and within the buffer's capacity
    /// at the call's entry ([`decode::redirected_bytes`]): a resolver then sees
    /// the reply come from the server that it asked. The write is a result of
    /// the call and is never restored. A write that fails is noted as a soft
    /// refusal, [`RefusalKind::MemoryNotWritten`] to the server over UDP, and
    /// changes nothing else. Every other source address stays as it is.
    fn rewrite_sources(
        &mut self,
        pid: pid_t,
        receive: &Receive,
        result: Option<i64>,
    ) {
        let Some(result) = result.filter(|result| *result >= 0) else {
            return;
        };
        let thread = sys::Thread(pid);
        let sources = decode::received_sources(
            receive.number,
            receive.arguments,
            result,
            &receive.capacities,
            &thread,
        );
        for received in sources {
            let Some(server) = self.udp_server(received.source) else {
                continue;
            };
            let written = in_family(server, received.source)
                .and_then(|server| decode::redirected_bytes(&received.bytes, server))
                .filter(|bytes| bytes.len() == received.bytes.len())
                .map(|bytes| thread.write_memory(received.address, &bytes));
            if !matches!(written, Some(Ok(()))) {
                self.note_refusal(pid, SoftRefusal {
                    kind: RefusalKind::MemoryNotWritten,
                    target: Connection::Ip(server, Some(Protocol::Udp)),
                });
            }
        }
    }

    /// Sort the IPv4 and IPv6 destinations of the call `call` that the thread
    /// `pid` is entering (see [`Sorted`]): with `redirecting`, the protocol of
    /// a UDP or TCP socket whose DNS destinations the loop redirects, a
    /// destination at an endpoint that [`Tree::dns`] gave for that protocol is
    /// a join, when its bytes are a patch in flight in the thread's process,
    /// and otherwise known; one at port 53 is a server; and every other one is
    /// for the checks. Without `redirecting`, every destination is for the
    /// checks.
    fn sort_destinations(
        &self,
        pid: pid_t,
        call: &decode::Call,
        redirecting: Option<Protocol>,
    ) -> Sorted {
        let mut sorted = Sorted::default();
        let Some(protocol) = redirecting else {
            sorted.others = call.destinations().collect();
            return sorted;
        };
        if call.destination_bytes().iter().any(|original| {
            original.destination.port() == DNS_PORT
                || self
                    .endpoints
                    .contains_key(&(protocol, original.destination))
        }) {
            sorted.process = sys::thread_group(pid).ok();
        }
        for original in call.destination_bytes() {
            let destination = original.destination;
            if let Some(server) = self.endpoints.get(&(protocol, destination)).copied() {
                if sorted.process.is_some_and(|group| {
                    self.patches.holds(group, original.address, &original.bytes)
                }) {
                    sorted.joins.push((original.clone(), server));
                } else {
                    sorted.known.push((destination, server));
                }
            } else if destination.port() == DNS_PORT {
                sorted.servers.push(original.clone());
            } else {
                sorted.others.push(destination);
            }
        }
        sorted
    }

    /// Check the destinations `others` of the network call `call` that the
    /// thread `pid` is entering, with the `registers` that the loop read at its
    /// seccomp stop, on its socket `fd` as [`Tree::inspect`] gave it, in
    /// [`NetworkAccess::Deny`] and [`NetworkAccess::Allow`]: every destination
    /// of the call that the loop does not redirect, with a destination that
    /// could not be read and the unspecified family (see
    /// [`Tree::check_network`]). Return `Err` when the call was denied.
    fn check_others(
        &mut self,
        pid: pid_t,
        registers: libc::user_regs_struct,
        call: &decode::Call,
        others: &[SocketAddr],
        (fd, inspected): (c_int, &Result<(OwnedFd, Protocol), String>),
    ) -> Result<(), Denied> {
        let protocol = inspected.as_ref().ok().map(|(_, protocol)| *protocol);
        let name = call.name();
        let first = others.first().copied();
        let allow = match &self.network {
            NetworkAccess::AllowAll => return Ok(()),
            NetworkAccess::Deny => None,
            NetworkAccess::Allow(list) => Some(Arc::clone(list)),
        };
        if allow.is_none()
            && let Some(destination) = first
        {
            let reason = DenialReason::NotAllowed;
            self.deny(
                pid,
                Some(registers),
                name,
                protocol,
                Some(destination),
                reason,
            );
            return Err(Denied);
        }
        if let Some(detail) = call.unread_destination() {
            let reason = DenialReason::UnreadDestination {
                detail: detail.to_owned(),
            };
            self.deny(pid, Some(registers), name, protocol, None, reason);
            return Err(Denied);
        }
        if call.unspecified_family() {
            let reason = DenialReason::UnspecifiedFamily;
            self.deny(pid, Some(registers), name, protocol, None, reason);
            return Err(Denied);
        }
        let Some(list) = allow else {
            return Ok(());
        };
        if others.is_empty() {
            return Ok(());
        }
        let (socket, protocol) = match inspected {
            Ok((socket, protocol)) => (socket, *protocol),
            Err(detail) => {
                let reason = DenialReason::UninspectableSocket {
                    detail: detail.clone(),
                };
                self.deny(pid, Some(registers), name, None, first, reason);
                return Err(Denied);
            },
        };
        self.check_list(
            pid,
            registers,
            call,
            (&list, others),
            (fd, socket),
            protocol,
        )
    }

    /// Check the network call `call` that the thread `pid` is entering, with the
    /// `registers` that the loop read at its seccomp stop, against `list`, on
    /// its socket `fd`, of `protocol`, through its copy (see
    /// [`Tree::check_network`]): deny it unless the list allows every one of
    /// `destinations`, and shut the socket of a UDP `connect` that the list
    /// allows only as glibc's probe down for writing, or deny it when that
    /// fails.
    fn check_list(
        &mut self,
        pid: pid_t,
        registers: libc::user_regs_struct,
        call: &decode::Call,
        (list, destinations): (&LiveAllowList, &[SocketAddr]),
        (fd, socket): (c_int, &OwnedFd),
        protocol: Protocol,
    ) -> Result<(), Denied> {
        let name = call.name();
        let kind = if name == "connect" {
            CallKind::Connect
        } else {
            CallKind::Send
        };
        let mut probe = false;
        for &destination in destinations {
            match list.matches(kind, Some(protocol), destination) {
                Some(AllowMatch::Exact) => {},
                Some(AllowMatch::Probe) => probe = true,
                None => {
                    let reason = DenialReason::NotAllowed;
                    self.deny(
                        pid,
                        Some(registers),
                        name,
                        Some(protocol),
                        Some(destination),
                        reason,
                    );
                    return Err(Denied);
                },
            }
        }
        // A UDP `connect` allowed only as glibc's probe must leave a socket that
        // sends nothing, since later sends on a connected socket are not
        // stopped. Shutting it down for writing before the call runs leaves no
        // window for another thread; if that fails, the call is denied.
        if probe && let Err(error) = sys::stop_sending(socket) {
            let detail = format!("could not stop descriptor {fd} from sending: {error}");
            let reason = DenialReason::UninspectableSocket { detail };
            let first = destinations.first().copied();
            self.deny(pid, Some(registers), name, Some(protocol), first, reason);
            return Err(Denied);
        }
        Ok(())
    }

    /// Redirect each of the sorted `servers` (see [`Sorted`]), a port 53
    /// destination of the call `call` on a socket of `protocol`, UDP or TCP,
    /// that the thread `pid` is entering, with the `registers` that the loop
    /// read at its seccomp stop: for each, ask the request's [`DnsRedirect`] for the
    /// endpoint of `protocol` and the original server, and patch the socket
    /// address in the thread's memory, through the table of patches, with the
    /// endpoint's address and port, keeping its family, its length and the flow
    /// information of an IPv6 address, with a zero scope
    /// ([`decode::redirected_bytes`]). This is the socket address of `connect`
    /// and `sendto`, the `msg_name` of `sendmsg`, and the `msg_name` of each
    /// message of `sendmmsg` to port 53. An IPv4-mapped server in an IPv6
    /// socket address is a server of the IPv6 family. Calls that name the same
    /// bytes at once, from one thread or several, share one patch with the same
    /// endpoint (see [`Patches::apply`]); each of `joins`, a destination whose
    /// bytes are already such a patch in flight, with its original server,
    /// counts as one more user of it, since its call read the endpoint that
    /// another call wrote. The redirected destinations then run unchecked by
    /// the allow-list, and are not denied in [`NetworkAccess::Deny`]; the
    /// call's connections name the original servers, and the peer of a
    /// `connect` must be the endpoint (see [`Tree::check_peer`]).
    ///
    /// When a destination has no endpoint, or its patch cannot be written or
    /// shared, the whole call is refused softly (see [`Tree::refuse`]), with
    /// [`RefusalKind::NoEndpoint`] or [`RefusalKind::MemoryNotWritten`], after
    /// every patch that it already made is released, so that a call to port 53
    /// never runs without its redirect.
    fn redirect(
        &mut self,
        pid: pid_t,
        registers: libc::user_regs_struct,
        call: &decode::Call,
        protocol: Protocol,
        sorted: &Sorted,
    ) -> Result<Vec<Redirect>, Denied> {
        let name = call.name();
        let process = sorted.process;
        let mut redirects =
            Vec::with_capacity(sorted.servers.len().saturating_add(sorted.joins.len()));
        let planned = sorted
            .servers
            .iter()
            .map(|original| (original, original.destination, None))
            .chain(
                sorted
                    .joins
                    .iter()
                    .map(|(original, server)| (original, *server, Some(original.destination))),
            );
        for (original, server, joined) in planned {
            let target = Connection::Ip(server, Some(protocol));
            let endpoint = match joined {
                Some(endpoint) => Some(endpoint),
                None => {
                    self.dns
                        .as_ref()
                        .and_then(|dns| dns.endpoint(protocol, server))
                },
            };
            let Some(endpoint) = endpoint else {
                self.undo_redirects(pid, &redirects);
                self.refuse(pid, registers, name, RefusalKind::NoEndpoint, target);
                return Err(Denied);
            };
            // A shared patch writes the bytes that are already in place.
            let bytes = if joined.is_some() {
                Some(original.bytes.clone())
            } else {
                decode::redirected_bytes(&original.bytes, endpoint)
            };
            let address = original.address;
            let applied = match (bytes, process) {
                (Some(bytes), Some(process)) => {
                    self.patches
                        .apply(process, &sys::Thread(pid), address, &bytes)
                        .ok()
                        .map(|()| {
                            Redirect {
                                process,
                                address,
                                server,
                                endpoint,
                            }
                        })
                },
                _ => None,
            };
            let Some(redirect) = applied else {
                self.undo_redirects(pid, &redirects);
                self.refuse(pid, registers, name, RefusalKind::MemoryNotWritten, target);
                return Err(Denied);
            };
            redirects.push(redirect);
        }
        for redirect in &redirects {
            self.endpoints
                .insert((protocol, redirect.endpoint), redirect.server);
        }
        Ok(redirects)
    }

    /// Release, last first, the patches `redirects` that the call that the
    /// thread `pid` is entering made, because the call does not run: the
    /// original bytes come back when no other call shares a patch. A release
    /// that fails changes nothing more, and a change that it finds denies
    /// nothing, since the call does not run.
    fn undo_redirects(
        &mut self,
        pid: pid_t,
        redirects: &[Redirect],
    ) {
        for redirect in redirects.iter().rev() {
            drop(
                self.patches
                    .release(redirect.process, &sys::Thread(pid), redirect.address),
            );
        }
    }

    /// Refuse softly the network call `system_call` to `target` that the thread
    /// `pid` is entering, with the `registers` that the loop read at its seccomp
    /// stop, for the reason `kind`: skip the call, so that it returns
    /// `ECONNREFUSED` without running, and the command goes on, as a resolver
    /// moves to its next server; note the refusal in the outcome, and with the
    /// process tree also attribute it to the program that the thread's process
    /// runs. Nothing is denied and nothing is killed, unless the registers
    /// cannot be written, which would let the call run: the call is then
    /// denied as [`DenialReason::UninspectableSocket`] (see [`Tree::report`]),
    /// so that the loop kills the thread at this stop, in
    /// [`NetworkAccess::Deny`] and [`NetworkAccess::Allow`], and for a
    /// [`RefusalKind::UnixSocket`], which only a request whose `sockets` is not
    /// [`SocketAccess::AllowAll`] makes, in every network mode: a decided
    /// refusal never fails open.
    fn refuse(
        &mut self,
        pid: pid_t,
        registers: libc::user_regs_struct,
        system_call: &str,
        kind: RefusalKind,
        target: Connection,
    ) {
        if let Err(error) = skip(pid, registers, libc::ECONNREFUSED) {
            if refusal_fails_closed(self.checks(), kind) {
                let (protocol, destination) = match &target {
                    Connection::Ip(destination, protocol) => (*protocol, Some(*destination)),
                    Connection::UnixPath(..) | Connection::UnixAbstract(_) => (None, None),
                };
                let detail = format!("could not refuse the call softly: {error}");
                let reason = DenialReason::UninspectableSocket { detail };
                self.report(pid, system_call, protocol, destination, None, reason);
            }
            return;
        }
        self.note_refusal(pid, SoftRefusal { kind, target });
    }

    /// Note the soft refusal `refusal` of a call of the thread `pid` in the
    /// outcome, and with the process tree also attribute it to the program that
    /// the thread's process runs.
    fn note_refusal(
        &mut self,
        pid: pid_t,
        refusal: SoftRefusal,
    ) {
        if let Some(caller) = self.current(pid)
            && let Some(processes) = self.processes.as_mut()
        {
            processes.refuse(caller, refusal.clone());
        }
        self.outcome.refusals.insert(refusal);
    }

    /// Inspect the socket `fd` of the thread `pid`: copy it into this process
    /// with `pidfd_getfd`, through the process descriptor of the thread's
    /// process, which the loop opens at the first inspection in that process and
    /// keeps until the process ends; check that the copy is the thread's own
    /// descriptor, which it is not when the thread has a descriptor table of its
    /// own; and read the socket's protocol with `SO_PROTOCOL`. Return the copy
    /// and the protocol, or what failed, for a denial that fails closed.
    fn inspect(
        &mut self,
        pid: pid_t,
        fd: c_int,
    ) -> Result<(OwnedFd, Protocol), String> {
        let process = sys::thread_group(pid)
            .map_err(|error| format!("could not read the process of thread {pid}: {error}"))?;
        let handle = match self.handles.entry(process) {
            btree_map::Entry::Occupied(entry) => entry.into_mut(),
            btree_map::Entry::Vacant(entry) => {
                // The process is a tracee that the loop has not collected, so its
                // ID still names it.
                let handle = sys::process_handle(process).map_err(|error| {
                    format!("could not open a process descriptor of process {process}: {error}")
                })?;
                entry.insert(handle)
            },
        };
        let copy = sys::copy_descriptor(handle, fd).map_err(|error| {
            format!("could not copy descriptor {fd} of process {process}: {error}")
        })?;
        match sys::same_object(&copy, pid, fd) {
            Ok(true) => {},
            Ok(false) => {
                return Err(format!(
                    "descriptor {fd} of process {process} is not that of thread {pid}"
                ));
            },
            Err(error) => {
                return Err(format!(
                    "could not compare descriptor {fd} of thread {pid} with its copy: {error}"
                ));
            },
        }
        let number = sys::socket_protocol(&copy).map_err(|error| {
            format!("could not read the protocol of descriptor {fd} of process {process}: {error}")
        })?;
        Ok((copy, Protocol::from_number(number)))
    }

    /// Follow a thread or process that the thread `creator` just created at an
    /// `event`, and with the process tree, note the creation.
    ///
    /// After the escalation a new thread is killed at once: its first stop may
    /// still be pending, and nothing else would signal it before then. During the
    /// grace period after cancellation it runs, as it does without cancellation.
    fn created(
        &mut self,
        creator: pid_t,
        child: pid_t,
        event: c_int,
    ) -> io::Result<()> {
        if let Some(processes) = self.processes.as_mut() {
            // A thread that exited before both its first stop and this event left
            // nothing to attribute, and is not noted, so its ID names nothing.
            let early = processes.awaits_creation(child);
            if early || !self.exited_unannounced.contains(&child) {
                let how = match event {
                    libc::PTRACE_EVENT_FORK => Creation::Fork,
                    libc::PTRACE_EVENT_VFORK => Creation::Vfork,
                    _ => {
                        Creation::Clone {
                            thread: !early && !leads_its_process(child),
                        }
                    },
                };
                processes.created(creator, child, how);
            }
        }
        if self.exited_unannounced.remove(&child) {
            // It already exited, and its exit has been collected.
            return Ok(());
        }
        if let Some(tracee) = self.tracees.get_mut(&child) {
            // Its first stop came first and was handled: after the escalation it
            // was killed then; otherwise it may be running now, and only the live
            // set and its next stop may signal it.
            tracee.announced = true;
            return Ok(());
        }
        // A fork or vfork always starts a process; a clone starts a thread unless
        // it was asked for a process.
        let leader = event != libc::PTRACE_EVENT_CLONE || leads_its_process(child);
        self.adopt(child, Tracee::new(true, true), leader)?;
        if self.escalation.is_escalated() {
            // The new thread has not run since it was created, so it cannot have
            // run `exec`, and its ID still names it.
            return unless_vanished(sys::kill(child, libc::SIGKILL));
        }
        Ok(())
    }

    /// With the process tree, note the successful `exec` that the thread `former`
    /// made and that now runs under `pid`: the process runs the program that the
    /// call names, with the arguments that it passed, and the call belongs to it.
    fn exec_started(
        &mut self,
        pid: pid_t,
        former: pid_t,
    ) {
        let Some(processes) = self.processes.as_mut() else {
            return;
        };
        let pending = self
            .tracees
            .get_mut(&pid)
            .and_then(|tracee| tracee.pending.as_mut());
        let (path, vector) = pending.as_ref().map_or((None, Vec::new()), |pending| {
            (pending.call.program().cloned(), pending.arguments.clone())
        });
        let started = processes.exec(pid, former, path, vector);
        if let Some(pending) = pending {
            pending.caller = started;
        }
    }

    /// Handle a `ptrace` event stop, then resume the thread, or kill it after the
    /// escalation.
    ///
    /// The event is handled even after the escalation, so a thread or process
    /// created at this stop is followed and killed before the loop can end.
    fn event_stop(
        &mut self,
        pid: pid_t,
        event: c_int,
    ) -> io::Result<()> {
        let message = match sys::event_message(pid) {
            Ok(message) => message,
            // A thread that vanished cannot say what it created; a created thread
            // still reports its first stop, and the loop waits for it.
            Err(error) => return unless_vanished(Err(error)),
        };
        let escalated = self.escalation.is_escalated();
        match event {
            libc::PTRACE_EVENT_FORK | libc::PTRACE_EVENT_VFORK | libc::PTRACE_EVENT_CLONE => {
                self.created(pid, message_pid(message)?, event)?;
            },
            libc::PTRACE_EVENT_EXEC => {
                // The memory of the former program is gone, and the patches in it
                // with it, and so is a receive call of the former leader, whose
                // buffers it named.
                self.patches.forget(pid);
                if let Some(tracee) = self.tracees.get_mut(&pid) {
                    tracee.receive = None;
                }
                // A thread other than the leader that runs `exec` takes over the
                // leader's ID, and its former ID disappears without an exit. The
                // live set never held that ID, so nothing has signaled it. The
                // `exec` call it is in continues under the leader's ID, and a call
                // the former leader was in ended with it.
                let former = message_pid(message)?;
                if former != pid {
                    let call = self.forget(former);
                    let ended = match self.tracees.get_mut(&pid) {
                        Some(tracee) => mem::replace(&mut tracee.pending, call),
                        None => call,
                    };
                    if let Some(ended) = ended {
                        self.finish(pid, ended, None);
                    }
                }
                self.exec_started(pid, former);
                // The thread that ran the `exec` survived any signal that the loop
                // delivered to it.
                self.survived(former);
                // The process lived on in the new program, so Linux dropped every
                // signal that the loop delivered to it and that would have ended
                // it; the new program receives them before it runs.
                self.send_again(pid)?;
            },
            libc::PTRACE_EVENT_SECCOMP if !escalated => self.seccomp_stop(pid, message),
            _ => {},
        }
        // A call that the loop denied at this stop escalated just now.
        if escalated || self.escalation.is_escalated() {
            return self.kill(pid);
        }
        self.resume(pid, 0)
    }

    /// Mark the run as incompletely traced because the registers of thread `pid`
    /// could not be read at a system call, which the loop then cannot judge.
    fn unreadable_registers(
        &mut self,
        pid: pid_t,
        error: &io::Error,
    ) {
        self.incomplete(self.current(pid), IncompleteReason::Other {
            detail: format!(
                "could not read the registers of thread {pid} at a system call: {error}"
            ),
        });
    }

    /// Handle the entry of a call that can make the trace incomplete: mark the run
    /// with the process and the call when the call, with its arguments, marks it,
    /// unless the run is already marked and the request did not ask for the process
    /// tree, which lists every reason. The call then runs unchanged.
    fn untraceable_entry(
        &mut self,
        pid: pid_t,
    ) {
        if self.outcome.incomplete.is_some() && self.processes.is_none() {
            return;
        }
        let registers = match sys::registers(pid) {
            Ok(registers) => registers,
            // A thread that vanished makes no call.
            Err(error) if vanished(&error) => return,
            Err(error) => {
                self.unreadable_registers(pid, &error);
                return;
            },
        };
        let made = c_long::try_from(registers.orig_rax)
            .ok()
            .and_then(|number| {
                decode::untraceable(number, arguments(&registers), &sys::Thread(pid))
            });
        if let Some(made) = made {
            self.incomplete(self.current(pid), IncompleteReason::UntraceableSystemCall {
                detail: format!("process {pid} {made}"),
            });
        }
    }

    /// Handle the entry of a native call that the tracer does not know: note its
    /// number, the low 32 bits of the number register, as the filter saw it, and
    /// with the process tree, attribute it to the program of the thread's process.
    /// The call then runs unchanged, and the trace stays complete.
    fn unknown_entry(
        &mut self,
        pid: pid_t,
    ) {
        match sys::registers(pid) {
            Ok(registers) => {
                let low = registers.orig_rax & u64::from(u32::MAX);
                if let Ok(number) = u32::try_from(low) {
                    self.outcome.unknown_system_calls.insert(number);
                    if let (Some(program), Some(processes)) =
                        (self.current(pid), self.processes.as_mut())
                    {
                        processes.unknown(program, number);
                    }
                }
            },
            // A thread that vanished makes no call.
            Err(error) if vanished(&error) => {},
            Err(error) => self.unreadable_registers(pid, &error),
        }
    }

    /// Handle a seccomp stop with the filter's return data. A tracked call is
    /// decoded, and the thread is resumed to its exit. A call that can make the
    /// trace incomplete is judged, and a native call that the tracer does not know
    /// is noted, at its entry only. A non-native call marks the run as incompletely
    /// traced; in [`NetworkAccess::Deny`] and [`NetworkAccess::Allow`], one that
    /// is a network call, as [`non_native_network_call`] tells, is also denied,
    /// with [`DenialReason::NonNativeCall`], no protocol and no destination, since
    /// the loop does not read its arguments. One whose registers cannot be read
    /// may be a network call, so in those modes it is denied too, with
    /// [`DenialReason::UnreadDestination`].
    fn seccomp_stop(
        &mut self,
        pid: pid_t,
        data: c_ulong,
    ) {
        let (kind, interface) = match u16::try_from(data) {
            Ok(filter::DATA_TRACKED) => {
                self.system_call_entry(pid);
                return;
            },
            Ok(filter::DATA_UNTRACEABLE) => {
                self.untraceable_entry(pid);
                return;
            },
            Ok(filter::DATA_UNKNOWN) => {
                self.unknown_entry(pid);
                return;
            },
            Ok(filter::DATA_FOREIGN_ARCH) => {
                (filter::DATA_FOREIGN_ARCH, "the 32-bit `int 0x80` interface")
            },
            Ok(filter::DATA_X32) => (filter::DATA_X32, "the x32 interface"),
            Ok(_) | Err(_) => return,
        };
        let checks = self.checks();
        let marks = self.outcome.incomplete.is_none() || self.processes.is_some();
        if !checks && !marks {
            return;
        }
        let registers = sys::registers(pid);
        let call = registers.as_ref().map_or_else(
            |_| "a system call".to_owned(),
            |registers| {
                format!(
                    "system call {}",
                    registers.orig_rax & !c_ulong::from(filter::X32_SYSCALL_BIT)
                )
            },
        );
        if marks {
            self.incomplete(self.current(pid), IncompleteReason::NonNativeSystemCall {
                detail: format!("process {pid} made {call} through {interface}"),
            });
        }
        if !checks {
            return;
        }
        match registers {
            Ok(registers) => {
                if let Some(name) = non_native_network_call(kind, registers.orig_rax, registers.rbx)
                {
                    self.deny(
                        pid,
                        Some(registers),
                        name,
                        None,
                        None,
                        DenialReason::NonNativeCall {
                            detail: format!("`{name}` as {call} through {interface}"),
                        },
                    );
                }
            },
            // A thread that vanished makes no call.
            Err(error) if vanished(&error) => {},
            Err(error) => {
                self.deny(
                    pid,
                    None,
                    UNKNOWN_CALL,
                    None,
                    None,
                    DenialReason::UnreadDestination {
                        detail: format!(
                            "could not read the registers of thread {pid} at a system call through \
                         {interface}: {error}"
                        ),
                    },
                );
            },
        }
    }

    /// Deny the network call `system_call` on a socket of `protocol`, or of a
    /// protocol that the loop did not learn when it is `None`, to `destination`,
    /// or to a destination that the loop does not know when it is `None`, that the
    /// thread `pid` is entering, with the `registers` that the loop read at the
    /// call's seccomp stop, or `None` when it could not read them: skip the call,
    /// so it returns
    /// `EACCES` without running, note the first denial of the run, and with the
    /// process tree also attribute it to the program that the thread's process
    /// runs; then escalate, so the loop kills the thread at once, and every live
    /// process with it (see [`Tree::kill`]).
    ///
    /// The program of the denial is the one that the process tree attributes the
    /// call to, and otherwise the target of `/proc/<pid>/exe`, or `None` when
    /// neither is known.
    fn deny(
        &mut self,
        pid: pid_t,
        registers: Option<libc::user_regs_struct>,
        system_call: &str,
        protocol: Option<Protocol>,
        destination: Option<SocketAddr>,
        reason: DenialReason,
    ) {
        // When the registers cannot be read or written, the call still does not
        // run: the loop does not resume the thread, and the kernel runs no call
        // for a thread that the `SIGKILL` of the escalation reaches at this stop.
        if let Some(registers) = registers {
            drop(skip(pid, registers, libc::EACCES));
        }
        self.report(pid, system_call, protocol, destination, None, reason);
    }

    /// Note the denial of the network call `system_call` that the thread `pid`
    /// made, on a socket of `protocol` to `destination`, each `None` when the
    /// loop does not know it, and that reached `peer` instead, when it did:
    /// note it as the first denial of the run, and with the process tree also
    /// attribute it to the program that the thread's process runs; then
    /// escalate, so the loop kills the thread at once, and every live process
    /// with it (see [`Tree::kill`]).
    ///
    /// The program of the denial is the one that the process tree attributes the
    /// call to, and otherwise the target of `/proc/<pid>/exe`, or `None` when
    /// neither is known.
    fn report(
        &mut self,
        pid: pid_t,
        system_call: &str,
        protocol: Option<Protocol>,
        destination: Option<SocketAddr>,
        peer: Option<SocketAddr>,
        reason: DenialReason,
    ) {
        let caller = self.current(pid);
        let attributed = match (self.processes.as_ref(), caller) {
            (Some(processes), Some(caller)) => processes.path(caller).cloned(),
            _ => None,
        };
        if self.outcome.denial.is_none() || attributed.is_some() {
            let process = sys::thread_group(pid).unwrap_or(pid);
            let denial = NetworkDenial {
                system_call: system_call.to_owned(),
                protocol,
                destination,
                peer,
                program: attributed.or_else(|| sys::executable(pid)),
                pid: u32::try_from(process).unwrap_or_default(),
                reason,
            };
            if let (Some(processes), Some(caller)) = (self.processes.as_mut(), caller) {
                processes.deny(caller, denial.clone());
            }
            self.outcome.denial.get_or_insert(denial);
        }
        self.escalation.escalate();
    }
}

/// The name of the network call that a non-native system call is, through the
/// interface that the filter's return data `kind` names, with the call `number`
/// and the first argument `first` as the registers hold them; or `None` for any
/// other call.
///
/// The calls are those that the loop checks natively, `connect`, `sendto`,
/// `sendmsg` and `sendmmsg`: through `socketcall` or directly on the 32-bit
/// interface, and by their x32 numbers, the 64-bit ones included. A `sendto`
/// without an address counts too, since the loop does not read the arguments.
fn non_native_network_call(
    kind: u16,
    number: c_ulong,
    first: c_ulong,
) -> Option<&'static str> {
    /// The 32-bit `socketcall`, whose first argument selects the socket call.
    const SOCKETCALL: c_ulong = 102;
    let low = number & c_ulong::from(u32::MAX);
    match kind {
        filter::DATA_FOREIGN_ARCH => {
            match low {
                SOCKETCALL => {
                    match first & c_ulong::from(u32::MAX) {
                        3 => Some("connect"),
                        11 => Some("sendto"),
                        16 => Some("sendmsg"),
                        20 => Some("sendmmsg"),
                        _ => None,
                    }
                },
                362 => Some("connect"),
                369 => Some("sendto"),
                370 => Some("sendmsg"),
                345 => Some("sendmmsg"),
                _ => None,
            }
        },
        filter::DATA_X32 => {
            match low & !c_ulong::from(filter::X32_SYSCALL_BIT) {
                42 => Some("connect"),
                44 => Some("sendto"),
                46 | 518 => Some("sendmsg"),
                307 | 538 => Some("sendmmsg"),
                _ => None,
            }
        },
        _ => None,
    }
}

/// The six argument registers of a system call, in order, from the registers of a
/// thread stopped at the call.
const fn arguments(registers: &libc::user_regs_struct) -> decode::Arguments {
    [
        registers.rdi,
        registers.rsi,
        registers.rdx,
        registers.r10,
        registers.r8,
        registers.r9,
    ]
}

/// The size of `struct sockaddr_storage`, to which the kernel cuts a longer
/// `msg_namelen` of `sendmsg` and `sendmmsg`.
const NAME_LIMIT: usize = 128;
/// The size of the start of `struct msghdr` that holds `msg_name`, a pointer,
/// and then `msg_namelen`.
const MESSAGE_NAME_SIZE: usize = 12;
/// The size of `struct mmsghdr`, the elements of the array of `sendmmsg`.
const MMSGHDR_SIZE: u64 = 64;
/// The most messages that one `sendmmsg` sends, `UIO_MAXIOV`.
const MOST_MESSAGES: u64 = 1024;

/// The range in the memory of the thread, which `inspect` reads, of each
/// socket address that the network call `name`, with the argument
/// `registers`, names, as its address and its length as the call gives it,
/// whatever the bytes decode as: the address and `addrlen` of `connect` and of
/// a `sendto` with an address, the `msg_name` and `msg_namelen` of `sendmsg`,
/// and of each message of `sendmmsg`, cut to [`MOST_MESSAGES`]; the kernel
/// reads at most [`NAME_LIMIT`] bytes of a `msg_name`, so its length is cut
/// there. A null `msg_name`, and a header that cannot be read, name nothing;
/// any other call names nothing.
fn named_ranges(
    name: &str,
    registers: &libc::user_regs_struct,
    inspect: &(impl decode::Inspect + ?Sized),
) -> Vec<(u64, usize)> {
    let [_, second, third, _, fifth, sixth] = arguments(registers);
    let low = |value: u64| usize::try_from(value & u64::from(u32::MAX)).unwrap_or(usize::MAX);
    let message = |header: u64| -> Option<(u64, usize)> {
        let mut bytes = [0_u8; MESSAGE_NAME_SIZE];
        if inspect.memory(header, &mut bytes).ok()? != MESSAGE_NAME_SIZE {
            return None;
        }
        let pointer = u64::from_ne_bytes(bytes.get(..8)?.try_into().ok()?);
        let length = u32::from_ne_bytes(bytes.get(8..MESSAGE_NAME_SIZE)?.try_into().ok()?);
        (pointer != 0).then(|| (pointer, low(u64::from(length)).min(NAME_LIMIT)))
    };
    match name {
        "connect" => vec![(second, low(third))],
        "sendto" if fifth != 0 => vec![(fifth, low(sixth))],
        "sendmsg" => message(second).into_iter().collect(),
        "sendmmsg" => {
            (0..(third & u64::from(u32::MAX)).min(MOST_MESSAGES))
                .filter_map(|index| {
                    index
                        .checked_mul(MMSGHDR_SIZE)
                        .and_then(|offset| second.checked_add(offset))
                        .and_then(&message)
                })
                .collect()
        },
        _ => Vec::new(),
    }
}

/// The IPv4 or IPv6 address and port that the socket address `bytes` names,
/// or `None` for another family or bytes too short for theirs.
fn ip_socket_address(bytes: &[u8]) -> Option<SocketAddr> {
    let family = c_int::from(u16::from_ne_bytes(bytes.get(..2)?.try_into().ok()?));
    let port = u16::from_be_bytes(bytes.get(2..4)?.try_into().ok()?);
    match family {
        libc::AF_INET => {
            let address: [u8; 4] = bytes.get(4..8)?.try_into().ok()?;
            Some(SocketAddr::from((address, port)))
        },
        libc::AF_INET6 => {
            let address: [u8; 16] = bytes.get(8..24)?.try_into().ok()?;
            Some(SocketAddr::from((address, port)))
        },
        _ => None,
    }
}

/// The address `server` in the family of `source`: itself in the same family,
/// an IPv4 server mapped into IPv6 for an IPv6 source, and an IPv4-mapped IPv6
/// server as IPv4 for an IPv4 source; `None` for any other IPv6 server and an
/// IPv4 source.
fn in_family(
    server: SocketAddr,
    source: SocketAddr,
) -> Option<SocketAddr> {
    match (server, source) {
        (SocketAddr::V4(_), SocketAddr::V4(_)) | (SocketAddr::V6(_), SocketAddr::V6(_)) => {
            Some(server)
        },
        (SocketAddr::V4(server), SocketAddr::V6(_)) => {
            Some(SocketAddr::from((
                server.ip().to_ipv6_mapped(),
                server.port(),
            )))
        },
        (SocketAddr::V6(server), SocketAddr::V4(_)) => {
            server
                .ip()
                .to_ipv4_mapped()
                .map(|address| SocketAddr::from((address, server.port())))
        },
    }
}

/// Whether a refusal of `kind` that the loop cannot apply, because it cannot
/// write the registers to skip the call, is denied (see [`Tree::refuse`]): in a
/// network mode that `checks`, and for a [`RefusalKind::UnixSocket`] in every
/// mode, so that a refusal of the request's `sockets` never lets the call run.
const fn refusal_fails_closed(
    checks: bool,
    kind: RefusalKind,
) -> bool {
    checks || matches!(kind, RefusalKind::UnixSocket)
}

/// Whether the abstract Unix socket `name` is one of the tree's own, by the
/// records `names` of the abstract names that the tree bound, each with its
/// network namespace: when one is recorded for the network namespace of the
/// connecting thread, which `namespace` reads, and only then. An unreadable
/// namespace is not the tree's own, and `namespace` is not called when no
/// record has the name.
fn own_abstract(
    names: &BTreeSet<((u64, u64), Vec<u8>)>,
    name: &[u8],
    namespace: impl FnOnce() -> io::Result<(u64, u64)>,
) -> bool {
    names.iter().any(|(_, recorded)| recorded == name)
        && namespace().is_ok_and(|namespace| names.contains(&(namespace, name.to_vec())))
}

/// The device and inode numbers of the socket file at the Unix socket path
/// `path`, as the thread `pid` sees it: read with `lstat` through the thread's
/// root, `/proc/<pid>/root`, so without following a final symbolic link.
///
/// # Errors
///
/// The error of `lstat`, such as `ENOENT` for a path that names nothing, or
/// `ENOTSOCK` for a file that is not a socket, such as a symbolic link, which
/// the kernel would follow to another file.
fn socket_file(
    pid: pid_t,
    path: &AbsolutePath,
) -> io::Result<(u64, u64)> {
    let inside = path
        .as_path()
        .strip_prefix("/")
        .unwrap_or_else(|_| path.as_path());
    let seen = Path::new("/proc")
        .join(pid.to_string())
        .join("root")
        .join(inside);
    let metadata = fs::symlink_metadata(seen)?;
    if !metadata.file_type().is_socket() {
        return Err(io::Error::from_raw_os_error(libc::ENOTSOCK));
    }
    Ok((metadata.dev(), metadata.ino()))
}

/// The path that the Unix socket path `path` reaches as the thread `pid` sees
/// it, which the kernel would connect to: looked up within the thread's root,
/// `/proc/<pid>/root`, with every `..` and every symbolic link resolved, the
/// final component included, and an absolute link read against that root, not
/// against the loop's own (see [`sys::reached_in_root`]). The result is the path
/// inside the thread's root. A relative path of the call is absolute already,
/// joined to the thread's working directory as the call was decoded.
///
/// # Errors
///
/// The error of opening or reading the thread's root, such as `ENOENT` for a
/// thread that has ended, or of the lookup, such as `ENOENT` for a missing
/// component, `EACCES` for a directory that cannot be searched or `ELOOP` for
/// a loop of links.
fn reached_socket(
    pid: pid_t,
    path: &AbsolutePath,
) -> io::Result<AbsolutePath> {
    let link = Path::new("/proc").join(pid.to_string()).join("root");
    let root = OwnedFd::from(fs::File::open(&link)?);
    let root_path = fs::read_link(&link)?;
    let reached = sys::reached_in_root(&root, &root_path, path.as_path())?;
    AbsolutePath::new(reached)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))
}

/// The device and inode numbers of the network namespace of the thread `pid`,
/// read with `stat` of `/proc/<pid>/ns/net`, which names the namespace's file.
///
/// # Errors
///
/// The error of `stat`, such as `ENOENT` for a thread that has ended.
fn network_namespace(pid: pid_t) -> io::Result<(u64, u64)> {
    let metadata = fs::metadata(
        Path::new("/proc")
            .join(pid.to_string())
            .join("ns")
            .join("net"),
    )?;
    Ok((metadata.dev(), metadata.ino()))
}

/// Follow the tree whose first process is `root`, which runs `request`, until
/// all of it has exited, and when the request asks for it, keep its process
/// tree; check the tree's IPv4 and IPv6 network calls as the request's
/// `network` says, and its Unix socket calls as its `sockets` says, and with
/// its `dns`, redirect its `connect`, `sendto`, `sendmsg` and `sendmmsg` calls
/// to port 53 to the DNS endpoints that it gives. `stdin_file`, the path of the
/// request's `stdin` file with its metadata when the tracer opened it, is
/// recorded as read, with that first-read state, before anything the tree does.
///
/// `root` must be a resumed tracee, and the only child, of the calling thread.
/// Until `escalation` is set, the loop follows the tree in full, also during the
/// grace period after cancellation; once it is set, every thread the loop sees is
/// killed. A network call that the loop denies sets it.
///
/// # Errors
///
/// Returns the error of a wait, a `ptrace` request or the live set, or
/// [`sys::stopped_waiting`] when the watchdog asked the tracing thread to end the
/// run. The tree may then still be running: the caller returns the error from the
/// tracing thread, whose end kills the tree (see "The cleanup of last resort").
pub(crate) fn follow(
    root: pid_t,
    live: &LiveProcesses,
    escalation: &Escalation,
    request: &RunRequest,
    stdin_file: Option<(AbsolutePath, FileMetadata)>,
) -> io::Result<Outcome> {
    let mut followed = Tree::new(root, live, escalation)?;
    followed.network.clone_from(&request.network);
    followed.dns.clone_from(&request.dns);
    followed
        .refused_sockets
        .clone_from(&request.refused_sockets);
    followed.sockets.clone_from(&request.sockets);
    if let Some((path, metadata)) = stdin_file {
        let outcome = &mut followed.outcome;
        outcome.first_reads.note(&path, metadata, &outcome.accesses);
        outcome.accesses.record(path, AccessKind::Read);
    }
    if request.tree {
        followed.keep_processes(request);
    }
    followed.run()?;
    followed.outcome.tree = followed.processes.take().map(Processes::into_tree);
    Ok(followed.outcome)
}

/// Put `root`, the first process of a started tree that the loop does not follow
/// yet, in the live set as its first process, so an interrupt for a request that
/// is already cancelled, and a forwarded signal, reach it.
///
/// # Errors
///
/// The error of a set that stays locked for [`kizz_threads::LOCK_PATIENCE`]. The
/// caller then returns it from the tracing thread at once, instead of going on
/// into a loop that could not lock the set either, and the thread's end kills the
/// tree (see "The cleanup of last resort").
pub(crate) fn track_root(
    live: &LiveProcesses,
    root: pid_t,
) -> io::Result<()> {
    track_root_within(live, root, kizz_threads::LOCK_PATIENCE)
}

/// [`track_root`], waiting at most `patience` for the live set, so a test can
/// hold the set and see the error at once.
///
/// # Errors
///
/// The error of a set that stays locked for `patience`.
fn track_root_within(
    live: &LiveProcesses,
    root: pid_t,
    patience: Duration,
) -> io::Result<()> {
    lock_within(live, patience)?.enter_first(root);
    Ok(())
}

/// Tests that drive the loop by hand with real traced processes, to stop it at
/// exactly the moment a test needs.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: helper processes and tests start plain std threads, and the tests \
              assert and lock"
)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        ffi::OsString,
        fs,
        io::{BufRead as _, BufReader, Read as _, Write as _},
        os::fd::OwnedFd,
        panic,
        path::Path,
        process::{Child, Command, Stdio},
        ptr,
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    use kizz_trace::{
        AbsolutePath, Cancellation, CaptureMode, EchoSink, NetworkAccess, RunRequest, SocketAccess,
        Stdin,
    };
    use libc::c_long;

    use super::*;
    use crate::{
        Launch, capture,
        spawn::{self, Program, Started},
        supervise, watch,
    };

    /// The variable that selects the helper mode of this test executable.
    const HELPER_VARIABLE: &str = "KIZZ_TRACE_UNIT_TEST_HELPER";
    /// The variable that names the file in which the helper mode `escape-exit`
    /// writes its first process's ID and its child's.
    const MARKER_VARIABLE: &str = "KIZZ_TRACE_UNIT_TEST_MARKER";
    /// How long a test waits for something another process does.
    const PATIENCE: Duration = Duration::from_secs(30);
    /// How long a test lets the live set stay locked before a lock of it fails, in
    /// place of [`kizz_threads::LOCK_PATIENCE`].
    const LIVE_SET_PATIENCE: Duration = Duration::from_millis(50);
    /// How long a test waits for a second delivery of a signal that must arrive
    /// once, or for a delivery that must not arrive.
    const SETTLE: Duration = Duration::from_millis(300);

    /// A signal handler that does nothing.
    extern "C" fn do_nothing(_signal: c_int) {}

    /// Suspend the calling thread for good.
    fn pause_forever() -> ! {
        loop {
            // SAFETY: `pause` has no requirements and is async-signal-safe.
            unsafe { libc::pause() };
        }
    }

    /// Park the calling thread for good.
    fn park_forever() {
        loop {
            thread::park();
        }
    }

    /// The work of a helper mode, run by this test executable when a test traces it
    /// with [`HELPER_VARIABLE`] set. In a normal test run it does nothing.
    #[test]
    fn helper_process() {
        let Some(mode) = std::env::var_os(HELPER_VARIABLE) else {
            return;
        };
        match mode.to_str() {
            Some("fork") => {
                // SAFETY: both sides only call `pause`, which is async-signal-safe.
                unsafe { libc::fork() };
                pause_forever();
            },
            Some("vfork") => {
                let unused: c_long = 0;
                // SAFETY: without `CLONE_VM` the child gets its own copy of memory,
                // as with `fork`, and both sides only call `pause`.
                unsafe {
                    libc::syscall(
                        libc::SYS_clone,
                        c_long::from(libc::CLONE_VFORK | libc::SIGCHLD),
                        unused,
                        unused,
                        unused,
                        unused,
                    )
                };
                pause_forever();
            },
            Some("clone") => {
                drop(thread::spawn(park_forever));
                pause_forever();
            },
            Some("thread-exec") => {
                // A thread that does not lead the process runs `exec`.
                drop(thread::spawn(|| {
                    let argv = [c"sleep".as_ptr(), c"1000".as_ptr(), ptr::null()];
                    // SAFETY: the program and the arguments are NUL-terminated
                    // strings, and `argv` is a null-terminated array.
                    unsafe { libc::execv(c"/bin/sleep".as_ptr(), argv.as_ptr()) };
                    panic!("could not run sleep: {}", io::Error::last_os_error());
                }));
                pause_forever();
            },
            Some(mode @ ("interrupt-leader-exec" | "interrupt-thread-exec")) => {
                // A `SIGINT` sent to the process waits in its shared pending set
                // until a thread that does not block it takes it, whichever thread
                // Linux wakes for it, so only a thread that does not block it can
                // take the interrupt. libtest runs this test on a thread of its
                // own while the leader waits for it. This thread blocks `SIGINT`
                // for good, and the thread that runs `exec` inherits the block
                // until the test releases it, after the interrupt was taken.
                set_interrupt_mask(libc::SIG_BLOCK);
                drop(thread::spawn(exec_when_released));
                if mode == "interrupt-thread-exec" {
                    // The test blocks `SIGINT` in the leader from its first stop on,
                    // before the process has any other thread, and every thread
                    // inherits that, so this new thread, which does not lead the
                    // process and unblocks it, is the only one that can take the
                    // interrupt.
                    drop(thread::spawn(|| {
                        set_interrupt_mask(libc::SIG_UNBLOCK);
                        mark_ready();
                        pause_forever();
                    }));
                } else {
                    // The leader, which libtest leaves with `SIGINT` unblocked once
                    // it has started this thread, is the only thread that does not
                    // block it, so it is the only one that can take the interrupt.
                    mark_ready();
                }
                pause_forever();
            },
            Some(mode @ ("dropped-default" | "dropped-caught" | "dropped-ignored")) => {
                // The process acts on `SIGINT` as the mode says, and a thread that
                // does not lead it waits to run `exec` until the test releases it.
                let action = match mode {
                    "dropped-caught" => {
                        let handler: extern "C" fn(c_int) = do_nothing;
                        handler as libc::sighandler_t
                    },
                    "dropped-ignored" => libc::SIG_IGN,
                    _ => libc::SIG_DFL,
                };
                // SAFETY: the action is the default or ignore action, or a handler
                // that does nothing, which is async-signal-safe.
                let previous = unsafe { libc::signal(libc::SIGINT, action) };
                assert_ne!(previous, libc::SIG_ERR, "could not set the SIGINT action");
                drop(thread::spawn(exec_when_released));
                mark_ready();
                pause_forever();
            },
            Some("broken-pipe") => {
                // Rust starts every program with `SIGPIPE` ignored; the helper
                // restores the default action and writes to a pipe whose read end
                // it closed, so the kernel raises `SIGPIPE`, which ends it.
                // SAFETY: restoring the default action has no requirements.
                let previous = unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
                assert_ne!(previous, libc::SIG_ERR, "could not set the SIGPIPE action");
                let (read, write) = sys::pipe().unwrap();
                drop(read);
                let mut write = fs::File::from(write);
                let error = write.write_all(b"x").unwrap_err();
                panic!("the write to a closed pipe did not end the helper: {error}");
            },
            Some("escape") => {
                // The child leaves the session and the process group of the first
                // process, makes the tracked call that tells the test that it is
                // ready, and waits for good; the first process waits for good too.
                // SAFETY: the child only calls `setsid`, `chdir` and `pause`, which
                // are async-signal-safe.
                if unsafe { libc::fork() } == 0 {
                    // SAFETY: as above; the path is a NUL-terminated string.
                    unsafe {
                        libc::setsid();
                        libc::chdir(c"/".as_ptr());
                    }
                    pause_forever();
                }
                pause_forever();
            },
            Some("escape-exit") => {
                // The child leaves the session and the process group of the first
                // process and waits for good, blocked, with no stop for the tracer;
                // the first process names both processes in the marker file and
                // exits.
                let marker = std::env::var_os(MARKER_VARIABLE).unwrap();
                // SAFETY: the child only calls `setsid` and `pause`, which are
                // async-signal-safe.
                let child = unsafe { libc::fork() };
                if child == 0 {
                    // SAFETY: as above.
                    unsafe { libc::setsid() };
                    pause_forever();
                }
                fs::write(marker, format!("{} {child}", std::process::id())).unwrap();
                // SAFETY: `_exit` ends the process at once, which is all it does.
                unsafe { libc::_exit(0) };
            },
            other => panic!("unknown helper mode {other:?}"),
        }
    }

    /// A request that runs this test executable in a helper mode.
    fn helper(mode: &str) -> RunRequest {
        let executable = std::env::current_exe().unwrap();
        let args = [
            "kizz_trace_linux",
            "--exact",
            "follow::tests::helper_process",
            "--nocapture",
            "--test-threads=1",
            "--quiet",
        ];
        RunRequest {
            program: AbsolutePath::new(executable).unwrap(),
            args: args.iter().map(OsString::from).collect(),
            env: BTreeMap::from([(OsString::from(HELPER_VARIABLE), OsString::from(mode))]),
            cwd: AbsolutePath::new("/").unwrap(),
            stdin: Stdin::Null,
            capture: CaptureMode::Split,
            echo: false,
            tree: false,
            terminal: false,
            network: NetworkAccess::AllowAll,
            dns: None,
            refused_sockets: BTreeSet::new(),
            sockets: SocketAccess::AllowAll,
        }
    }

    /// The signal set that holds only `SIGINT`.
    fn interrupt_set() -> libc::sigset_t {
        // SAFETY: `sigset_t` is plain data, for which all zero bytes are a valid
        // value.
        let mut set: libc::sigset_t = unsafe { mem::zeroed() };
        // SAFETY: `set` is a valid signal set, and `SIGINT` a valid signal.
        unsafe {
            libc::sigemptyset(&raw mut set);
            libc::sigaddset(&raw mut set, libc::SIGINT);
        }
        set
    }

    /// Block or unblock `SIGINT` in the calling thread, as `how` says.
    fn set_interrupt_mask(how: c_int) {
        let set = interrupt_set();
        // SAFETY: `set` is a valid signal set, and the old mask is not asked for.
        let ret = unsafe { libc::pthread_sigmask(how, &raw const set, ptr::null_mut()) };
        assert_eq!(ret, 0, "could not change the signal mask");
    }

    /// Tell the test that the helper is ready, with a tracked system call that
    /// nothing else in the helper makes and that changes nothing: `chdir` to `/`,
    /// the working directory of every helper.
    fn mark_ready() {
        // SAFETY: the path is a NUL-terminated string.
        let ret = unsafe { libc::chdir(c"/".as_ptr()) };
        assert_eq!(
            ret,
            0,
            "could not change to /: {}",
            io::Error::last_os_error()
        );
    }

    /// Wait until the test writes to standard input, then run `sleep` from this
    /// thread, which does not lead its process; the `exec` kills every other thread
    /// of the process. The program sleeps for as long as the test's patience, so a
    /// run that lost the interrupt would end late, with an exit code.
    fn exec_when_released() {
        let mut byte = [0_u8];
        io::stdin().read_exact(&mut byte).unwrap();
        // Another thread has already taken the interrupt, so none is pending for
        // this one, and the program must not start with `SIGINT` blocked.
        set_interrupt_mask(libc::SIG_UNBLOCK);
        let argv = [c"sleep".as_ptr(), c"30".as_ptr(), ptr::null()];
        // SAFETY: the program and the arguments are NUL-terminated strings, and
        // `argv` is a null-terminated array.
        unsafe { libc::execv(c"/bin/sleep".as_ptr(), argv.as_ptr()) };
        panic!("could not run sleep: {}", io::Error::last_os_error());
    }

    /// Whether a process or thread has exited: it no longer exists, or it is a
    /// zombie that only waits to be collected.
    fn has_exited(pid: pid_t) -> bool {
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return true;
        };
        let state = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.trim_start().chars().next());
        matches!(state, Some('Z' | 'X'))
    }

    /// Take the waiting state change of a known thread, if it has one, as
    /// [`next_change`] does. A thread whose ID was released by an `exec` that the
    /// loop has not handled yet has nothing to take.
    fn pending_known(
        live: &LiveProcesses,
        pid: pid_t,
    ) -> Option<c_int> {
        let pending = sys::pending(pid)
            .unwrap_or_else(|error| panic!("could not wait for thread {pid}: {error}"))?;
        take(live, pid, pending)
            .unwrap_or_else(|error| panic!("could not collect thread {pid}: {error}"))
    }

    /// How the test hands an event to the loop after cancellation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Handover {
        /// The grace period has ended, and the loop handles the event after the
        /// escalation.
        Event,
        /// The grace period has ended, and the watchdog kills the live processes
        /// before the loop handles the event, as when it escalates while the event
        /// happens. For a creation event, the creator is killed, so the loop never
        /// learns of the new thread from it.
        Watchdog,
        /// The watchdog interrupts the live processes before the loop handles the
        /// event, as when cancellation is requested while the event happens, and
        /// the loop then handles it during the grace period.
        Interrupt,
    }

    /// A helper that a test traces and follows by hand.
    struct Traced {
        /// The helper's first process.
        root: pid_t,
        /// The process descriptor of the first process, which collects it.
        handle: OwnedFd,
        /// One report per output pipe: whether its reader reached end of file.
        finished: mpsc::Receiver<bool>,
        /// The write end of the helper's standard input, when the test holds it.
        gate: Option<fs::File>,
        /// The read end of the start-failure pipe, kept open while the test runs.
        _report: OwnedFd,
    }

    /// Start the helper `mode` under `ptrace`, with a reader on each output pipe.
    fn trace_helper(mode: &str) -> Traced {
        trace(&helper(mode))
    }

    /// Start the helper `mode` like [`trace_helper`], with its standard input a pipe
    /// whose write end the test holds as [`Traced::gate`].
    fn trace_gated_helper(mode: &str) -> Traced {
        let mut request = helper(mode);
        request.stdin = Stdin::Bytes(Vec::new());
        trace(&request)
    }

    /// Start `request` under `ptrace`, with a reader on each output pipe.
    fn trace(request: &RunRequest) -> Traced {
        let program = Program::prepare(request).unwrap();
        let filter = filter::program().unwrap();
        let (child_stdio, tracer_stdio) = capture::pipes(request, None).unwrap();
        let (report, report_write) = sys::pipe().unwrap();
        let started = spawn::start(
            request,
            &program,
            &filter,
            child_stdio.as_ref(),
            report_write,
        );
        drop(child_stdio);
        let (root, handle) = match started {
            Ok(Started::Running(root, handle)) => (root, handle),
            other => panic!("the helper did not start: {other:?}"),
        };
        let (done, finished) = mpsc::channel();
        for (stream, pipe) in tracer_stdio.outputs {
            let done = done.clone();
            thread::spawn(move || {
                let echo: Option<&dyn EchoSink> = None;
                done.send(capture::collect(pipe, stream, echo).is_ok()).ok();
            });
        }
        Traced {
            root,
            handle,
            finished,
            gate: tracer_stdio.stdin,
            _report: report,
        }
    }

    /// Assert the invariant that keeps the watchdog's signals inside the tree:
    /// every ID in the live set names a followed thread that leads its process.
    fn assert_only_processes_are_live(
        tree: &Tree<'_>,
        live: &LiveProcesses,
    ) {
        for &pid in lock(live).unwrap().iter() {
            assert!(
                tree.tracees.contains_key(&pid),
                "the live ID {pid} is not followed"
            );
            assert_eq!(
                sys::thread_group(pid).unwrap(),
                pid,
                "the live ID {pid} names a thread that does not lead its process"
            );
        }
    }

    /// Follow the tree by hand, waiting only for threads the loop already knows, so
    /// a new thread's first stop stays pending, until `wanted` picks a stop, and
    /// return that thread and its wait status, taken as the loop takes it and not
    /// yet handled. The live-set invariant is checked before every round of waits.
    fn drive_until(
        tree: &mut Tree<'_>,
        live: &LiveProcesses,
        what: &str,
        wanted: impl Fn(pid_t, c_int) -> bool,
    ) -> (pid_t, c_int) {
        let deadline = Instant::now().checked_add(PATIENCE).unwrap();
        loop {
            assert!(Instant::now() < deadline, "the helper made no {what}");
            assert_only_processes_are_live(tree, live);
            let mut idle = true;
            let known: Vec<pid_t> = tree.tracees.keys().copied().collect();
            for pid in known {
                let Some(status) = pending_known(live, pid) else {
                    continue;
                };
                idle = false;
                if wanted(pid, status) {
                    return (pid, status);
                }
                tree.handle(pid, status).unwrap();
            }
            if idle {
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// Follow the tree by hand like [`drive_until`] while the loop holds the stop
    /// `held`, which it has taken and not handled yet: no change of that thread is
    /// taken or handled. Return the first change, other than the held stop, that
    /// `wanted` picks, as a wait reports it, not yet taken.
    fn drive_holding(
        tree: &mut Tree<'_>,
        live: &LiveProcesses,
        held: (pid_t, c_int),
        what: &str,
        wanted: impl Fn(pid_t, sys::Pending) -> bool,
    ) -> (pid_t, sys::Pending) {
        let deadline = Instant::now().checked_add(PATIENCE).unwrap();
        loop {
            assert!(Instant::now() < deadline, "the helper made no {what}");
            let mut idle = true;
            let known: Vec<pid_t> = tree.tracees.keys().copied().collect();
            for pid in known {
                let Some(pending) = sys::pending(pid)
                    .unwrap_or_else(|error| panic!("could not wait for thread {pid}: {error}"))
                else {
                    continue;
                };
                if (pid, pending) != (held.0, sys::Pending::Stopped(held.1)) && wanted(pid, pending)
                {
                    return (pid, pending);
                }
                if pid == held.0 {
                    continue;
                }
                idle = false;
                if let Some(status) = take(live, pid, pending).unwrap() {
                    tree.handle(pid, status).unwrap();
                }
            }
            if idle {
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// Block `SIGINT` in the traced thread `pid`, which is in a `ptrace` stop.
    fn block_interrupt(pid: pid_t) {
        let set = interrupt_set();
        // SAFETY: `PTRACE_SETSIGMASK` reads one kernel signal set, whose size is
        // the address argument, from the start of `set`, which is larger.
        let ret = unsafe {
            libc::ptrace(
                libc::PTRACE_SETSIGMASK,
                pid,
                ptr::without_provenance_mut::<libc::c_void>(mem::size_of::<u64>()),
                (&raw const set).cast::<libc::c_void>(),
            )
        };
        assert_eq!(
            ret,
            0,
            "could not block SIGINT in {pid}: {}",
            io::Error::last_os_error()
        );
    }

    /// The signal set `field`, such as `ShdPnd` or `SigBlk`, of the `/proc` status
    /// file `status`, as a bit set in which signal N is the bit N - 1.
    fn signal_set(
        status: &str,
        field: &str,
    ) -> u64 {
        let status = fs::read_to_string(status).unwrap();
        let set = status
            .lines()
            .find_map(|line| line.strip_prefix(field)?.strip_prefix(':'))
            .unwrap();
        u64::from_str_radix(set.trim(), 16).unwrap()
    }

    /// The signals pending for the whole process `pid`, as a bit set in which
    /// signal N is the bit N - 1.
    fn shared_pending(pid: pid_t) -> u64 {
        signal_set(&format!("/proc/{pid}/status"), "ShdPnd")
    }

    /// Whether the thread `tid` of the process `pid` blocks `SIGINT`.
    fn blocks_interrupt(
        pid: pid_t,
        tid: pid_t,
    ) -> bool {
        (signal_set(&format!("/proc/{pid}/task/{tid}/status"), "SigBlk") & INTERRUPT_BIT) != 0
    }

    /// The threads of the process `pid` that do not block `SIGINT`: the only
    /// threads that can take a `SIGINT` sent to the process, which waits in the
    /// process's shared pending set until one of them takes it.
    fn interrupt_takers(pid: pid_t) -> BTreeSet<pid_t> {
        fs::read_dir(format!("/proc/{pid}/task"))
            .unwrap()
            .map(|entry| {
                let name = entry.unwrap().file_name();
                name.to_str().unwrap().parse::<pid_t>().unwrap()
            })
            .filter(|&tid| !blocks_interrupt(pid, tid))
            .collect()
    }

    /// Wait until the thread `tid` of the process `pid`, which the helper leaves
    /// with `SIGINT` unblocked, no longer blocks it.
    ///
    /// glibc's `pthread_create` blocks every signal in the calling thread until it
    /// has started the new thread, so a leader that started a thread may still
    /// block `SIGINT` for a while after that thread has begun to run, and never
    /// blocks it again. The wait only lets the test observe the leader's final
    /// mask: a `SIGINT` sent while the leader still blocks it waits in the shared
    /// pending set, so the thread that takes it is the same either way.
    fn await_unblocked(
        pid: pid_t,
        tid: pid_t,
    ) {
        let deadline = Instant::now().checked_add(PATIENCE).unwrap();
        while blocks_interrupt(pid, tid) {
            assert!(
                Instant::now() < deadline,
                "thread {tid} kept SIGINT blocked"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Whether a wait status is a `ptrace` stop at `event`.
    fn is_event_stop(
        status: c_int,
        event: c_int,
    ) -> bool {
        libc::WIFSTOPPED(status)
            && libc::WSTOPSIG(status) == libc::SIGTRAP
            && sys::stop_event(status) == event
    }

    /// Let the loop finish after cancellation, and assert that it ended with every
    /// thread collected, the first process ended by `signal`, each of `others`
    /// gone, and no process left that holds an output pipe.
    fn finish_cancelled(
        mut tree: Tree<'_>,
        live: &LiveProcesses,
        traced: &Traced,
        others: &[pid_t],
        signal: c_int,
    ) {
        tree.run().unwrap();
        assert!(tree.tracees.is_empty());
        assert!(lock(live).unwrap().is_empty());
        assert_eq!(
            tree.outcome.termination,
            Some(Termination::Signaled(signal))
        );
        for &pid in others.iter().chain([&traced.root]) {
            assert!(has_exited(pid), "process {pid} survived cancellation");
        }
        for _ in 0..2 {
            assert_eq!(
                traced.finished.recv_timeout(PATIENCE),
                Ok(true),
                "an output pipe stayed open after cancellation"
            );
        }
    }

    /// Trace the helper `mode` and follow it by hand until a thread stops at a
    /// creation event `event`, with the new thread's first stop still pending.
    /// Then let the grace period end, hand the event over as `handover` says, and
    /// let the loop finish: the new thread must be gone too.
    fn cancel_at_creation(
        mode: &str,
        event: c_int,
        handover: Handover,
    ) {
        let traced = trace_helper(mode);
        let live = LiveProcesses::default();
        let escalation = Escalation::new().unwrap();
        let mut tree = Tree::new(traced.root, &live, &escalation).unwrap();
        let (creator, status) = drive_until(&mut tree, &live, "creation event", |_, status| {
            is_event_stop(status, event)
        });
        let created = message_pid(sys::event_message(creator).unwrap()).unwrap();
        assert!(
            !tree.tracees.contains_key(&created),
            "the new thread {created} was already followed"
        );
        escalation.escalate();
        match handover {
            Handover::Event => tree.handle(creator, status).unwrap(),
            Handover::Watchdog => kill_all(&live).unwrap(),
            Handover::Interrupt => panic!("a creation event is handed over after the escalation"),
        }
        assert_only_processes_are_live(&tree, &live);
        finish_cancelled(tree, &live, &traced, &[created], libc::SIGKILL);
    }

    /// Trace a helper whose thread that does not lead the process runs `exec`, and
    /// follow it by hand until the `exec` event, which the loop has not handled
    /// yet while the kernel has already released the thread's former ID. Then
    /// cancel, hand the event over as `handover` says, and let the loop finish.
    ///
    /// The former ID must never have been in the live set: the watchdog may signal
    /// only the process, whose ID the thread took over, with `SIGKILL` after the
    /// escalation as with the `SIGINT` that interrupts the tree.
    fn cancel_at_non_leader_exec(handover: Handover) {
        let traced = trace_helper("thread-exec");
        let root = traced.root;
        let live = LiveProcesses::default();
        let escalation = Escalation::new().unwrap();
        let mut tree = Tree::new(root, &live, &escalation).unwrap();
        let (runner, status) = drive_until(
            &mut tree,
            &live,
            "exec from a thread that does not lead its process",
            |pid, status| {
                is_event_stop(status, libc::PTRACE_EVENT_EXEC)
                    && sys::event_message(pid)
                        .and_then(message_pid)
                        .is_ok_and(|former| former != pid)
            },
        );
        let former = message_pid(sys::event_message(runner).unwrap()).unwrap();
        assert_eq!(runner, root, "the thread did not take over the leader's ID");
        assert!(
            tree.tracees.contains_key(&former),
            "the thread {former} was not followed before its exec"
        );
        assert!(
            !Path::new(&format!("/proc/{root}/task/{former}")).exists(),
            "the former ID {former} still names a thread of the process"
        );
        // The ID is released, and the loop has not seen that yet; the watchdog
        // would signal exactly the process.
        assert_eq!(lock(&live).unwrap().processes, BTreeSet::from([root]));
        let signal = match handover {
            Handover::Event => {
                escalation.escalate();
                tree.handle(runner, status).unwrap();
                assert!(!tree.tracees.contains_key(&former));
                libc::SIGKILL
            },
            Handover::Watchdog => {
                escalation.escalate();
                kill_all(&live).unwrap();
                libc::SIGKILL
            },
            Handover::Interrupt => {
                // The program the thread ran, `sleep`, ends at the interrupt, which
                // the loop delivers during the grace period.
                interrupt_all(&live).unwrap();
                assert_only_processes_are_live(&tree, &live);
                tree.handle(runner, status).unwrap();
                assert!(!tree.tracees.contains_key(&former));
                libc::SIGINT
            },
        };
        assert_only_processes_are_live(&tree, &live);
        finish_cancelled(tree, &live, &traced, &[], signal);
    }

    #[test]
    fn cancellation_at_a_fork_event_kills_the_new_process() {
        cancel_at_creation("fork", libc::PTRACE_EVENT_FORK, Handover::Event);
    }

    #[test]
    fn cancellation_at_a_vfork_event_kills_the_new_process() {
        cancel_at_creation("vfork", libc::PTRACE_EVENT_VFORK, Handover::Event);
    }

    #[test]
    fn cancellation_at_a_clone_event_kills_the_new_thread() {
        cancel_at_creation("clone", libc::PTRACE_EVENT_CLONE, Handover::Event);
    }

    #[test]
    fn a_process_created_while_its_creator_is_killed_is_still_killed() {
        cancel_at_creation("fork", libc::PTRACE_EVENT_FORK, Handover::Watchdog);
    }

    #[test]
    fn a_vforked_process_created_while_its_creator_is_killed_is_still_killed() {
        cancel_at_creation("vfork", libc::PTRACE_EVENT_VFORK, Handover::Watchdog);
    }

    #[test]
    fn a_thread_created_while_its_creator_is_killed_is_still_collected() {
        cancel_at_creation("clone", libc::PTRACE_EVENT_CLONE, Handover::Watchdog);
    }

    #[test]
    fn cancellation_at_a_non_leader_exec_signals_only_the_process() {
        cancel_at_non_leader_exec(Handover::Event);
    }

    #[test]
    fn the_watchdog_never_signals_the_former_id_of_a_non_leader_exec() {
        cancel_at_non_leader_exec(Handover::Watchdog);
    }

    #[test]
    fn the_interrupt_never_signals_the_former_id_of_a_non_leader_exec() {
        cancel_at_non_leader_exec(Handover::Interrupt);
    }

    /// The bit of `SIGINT`, signal 2, in a set of signals from `/proc`.
    const INTERRUPT_BIT: u64 = 0b10;

    /// Which thread of the helper takes the interrupt.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Taker {
        /// The thread that leads the process; the thread that runs `exec` takes
        /// over its ID.
        Leader,
        /// A thread that does not lead the process.
        Thread,
    }

    /// Trace a helper with a thread that does not lead its process and waits to run
    /// `exec`, interrupt it, and follow it by hand until `taker` stops to receive
    /// the interrupt. The loop takes that stop and, before it handles it, the
    /// waiting thread runs `exec`, which kills every other thread of the process,
    /// the taker included; only then does the loop handle the stop.
    ///
    /// The interrupt must not be lost with the taker: the stop was still in place,
    /// so the killed taker queued the signal again for its process, and the
    /// program that the `exec` started ends at it.
    ///
    /// A taker that does not lead the process is handed over once it has exited,
    /// before the loop collects its exit, which the `exec` waits for. A taker that
    /// leads it is handed over once the thread that ran `exec` has stopped at it
    /// under the leader's ID, and handling the taker's stop then must leave that
    /// `exec` stop alone for the loop to handle next.
    fn interrupt_meets_non_leader_exec(taker: Taker) {
        let mode = match taker {
            Taker::Leader => "interrupt-leader-exec",
            Taker::Thread => "interrupt-thread-exec",
        };
        let traced = trace_gated_helper(mode);
        let root = traced.root;
        let live = LiveProcesses::default();
        let escalation = Escalation::new().unwrap();
        let mut tree = Tree::new(root, &live, &escalation).unwrap();
        if taker == Taker::Thread {
            // The leader blocks `SIGINT` from its first stop on, before the
            // process has any other thread, and every thread inherits that.
            let (pid, status) = drive_until(&mut tree, &live, "first stop", |pid, status| {
                pid == root && libc::WIFSTOPPED(status)
            });
            block_interrupt(pid);
            tree.handle(pid, status).unwrap();
        }
        let (ready, status) =
            drive_until(&mut tree, &live, "sign that it is ready", |pid, status| {
                is_event_stop(status, libc::PTRACE_EVENT_SECCOMP)
                    && sys::registers(pid).is_ok_and(|registers| {
                        c_long::try_from(registers.orig_rax) == Ok(libc::SYS_chdir)
                    })
            });
        tree.handle(ready, status).unwrap();
        // Only the thread that the variant names can take the interrupt: it is the
        // one thread of the helper that does not block `SIGINT`, and none of the
        // others unblocks it before the test releases the thread that runs `exec`.
        let named = match taker {
            Taker::Leader => root,
            Taker::Thread => ready,
        };
        await_unblocked(root, named);
        assert_eq!(
            interrupt_takers(root),
            BTreeSet::from([named]),
            "another thread of the helper does not block SIGINT"
        );
        interrupt_all(&live).unwrap();
        let held = drive_until(&mut tree, &live, "stop for the interrupt", |_, status| {
            libc::WIFSTOPPED(status)
                && libc::WSTOPSIG(status) == libc::SIGINT
                && sys::stop_event(status) == 0
        });
        match taker {
            Taker::Leader => assert_eq!(held.0, root, "the leader did not take the interrupt"),
            Taker::Thread => {
                assert_ne!(held.0, root, "the leader took the interrupt");
                assert_eq!(held.0, ready, "another thread took the interrupt");
            },
        }
        // The loop has taken the stop. Now the waiting thread runs `exec`.
        traced.gate.as_ref().unwrap().write_all(b"x").unwrap();
        let (_, change) = drive_holding(
            &mut tree,
            &live,
            held,
            "exec from a thread that does not lead its process",
            |pid, pending| {
                match (taker, pending) {
                    (Taker::Leader, sys::Pending::Stopped(status)) => {
                        pid == root && is_event_stop(status, libc::PTRACE_EVENT_EXEC)
                    },
                    (Taker::Thread, sys::Pending::Ended) => pid == held.0,
                    _ => false,
                }
            },
        );
        assert_ne!(
            shared_pending(root) & INTERRUPT_BIT,
            0,
            "the interrupt was lost with the thread that took it"
        );
        tree.handle(held.0, held.1).unwrap();
        let exec = match change {
            sys::Pending::Stopped(exec) => {
                assert_eq!(
                    pending_known(&live, root),
                    Some(exec),
                    "handling the stop of the killed leader resumed the exec stop"
                );
                exec
            },
            sys::Pending::Ended => {
                drive_until(&mut tree, &live, "exec", |pid, status| {
                    pid == root && is_event_stop(status, libc::PTRACE_EVENT_EXEC)
                })
                .1
            },
        };
        assert_ne!(
            message_pid(sys::event_message(root).unwrap()).unwrap(),
            root,
            "the exec did not come from a thread that does not lead the process"
        );
        tree.handle(root, exec).unwrap();
        finish_cancelled(tree, &live, &traced, &[held.0], libc::SIGINT);
    }

    #[test]
    fn an_interrupt_taken_by_the_leader_survives_an_exec_by_another_thread() {
        interrupt_meets_non_leader_exec(Taker::Leader);
    }

    #[test]
    fn an_interrupt_taken_by_a_thread_survives_an_exec_by_another_thread() {
        interrupt_meets_non_leader_exec(Taker::Thread);
    }

    /// How the helper of [`interrupt_dropped_by_exec`] acts on `SIGINT`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Disposition {
        /// The default action, which ends the process.
        Default,
        /// A handler.
        Caught,
        /// The ignore action.
        Ignored,
    }

    /// Trace a helper that acts on `SIGINT` as `disposition` says and has a thread
    /// that does not lead its process and waits to run `exec`, interrupt it, sent
    /// to the whole process or, with `to_thread`, to its leader alone, and follow
    /// it by hand until a thread stops to receive the interrupt. The loop notes the
    /// interrupt as it does before it delivers a signal, and then resumes the
    /// thread without it, as Linux drops it when another thread's `exec` begins
    /// just after the thread was resumed with it; the waiting thread then runs
    /// `exec`, which succeeds, and the loop handles its `exec` stop.
    ///
    /// Linux cannot be made to drop the signal on purpose: the window lies between
    /// two kernel steps of the resumed thread, with no stop in between, so the
    /// test drops it in its place, which the process cannot tell apart.
    ///
    /// An interrupt sent to the whole process that it neither catches nor ignores
    /// must reach the program that the `exec` started, which ends at it. Any other
    /// is not noted and not sent again: the program receives no `SIGINT`, and
    /// runs until the test kills it.
    fn interrupt_dropped_by_exec(
        disposition: Disposition,
        to_thread: bool,
    ) {
        let mode = match disposition {
            Disposition::Default => "dropped-default",
            Disposition::Caught => "dropped-caught",
            Disposition::Ignored => "dropped-ignored",
        };
        let traced = trace_gated_helper(mode);
        let root = traced.root;
        let live = LiveProcesses::default();
        let escalation = Escalation::new().unwrap();
        let mut tree = Tree::new(root, &live, &escalation).unwrap();
        let (ready, status) =
            drive_until(&mut tree, &live, "sign that it is ready", |pid, status| {
                is_event_stop(status, libc::PTRACE_EVENT_SECCOMP)
                    && sys::registers(pid).is_ok_and(|registers| {
                        c_long::try_from(registers.orig_rax) == Ok(libc::SYS_chdir)
                    })
            });
        tree.handle(ready, status).unwrap();
        if to_thread {
            // SAFETY: `tgkill` has no memory-safety requirements; the leader is a
            // live thread of the traced helper, which the loop has not collected.
            let ret = unsafe {
                libc::syscall(
                    libc::SYS_tgkill,
                    c_long::from(root),
                    c_long::from(root),
                    c_long::from(libc::SIGINT),
                )
            };
            assert_eq!(ret, 0, "could not interrupt the leader");
        } else {
            interrupt_all(&live).unwrap();
        }
        let (taker, _) = drive_until(&mut tree, &live, "stop for the interrupt", |_, status| {
            libc::WIFSTOPPED(status)
                && libc::WSTOPSIG(status) == libc::SIGINT
                && sys::stop_event(status) == 0
        });
        let info = sys::signal_info(taker).unwrap().unwrap();
        tree.note_delivery(taker, libc::SIGINT, &info).unwrap();
        let noted = disposition == Disposition::Default && !to_thread;
        assert_eq!(
            tree.delivered
                .get(&root)
                .is_some_and(|signals| signals & INTERRUPT_BIT != 0),
            noted,
            "the interrupt was noted wrongly"
        );
        tree.resume(taker, 0).unwrap();
        traced.gate.as_ref().unwrap().write_all(b"x").unwrap();
        let (_, exec) = drive_until(&mut tree, &live, "exec", |pid, status| {
            pid == root
                && is_event_stop(status, libc::PTRACE_EVENT_EXEC)
                && sys::event_message(pid)
                    .and_then(message_pid)
                    .is_ok_and(|former| former != pid)
        });
        tree.handle(root, exec).unwrap();
        assert!(
            !tree.delivered.contains_key(&root),
            "the notes outlived the exec"
        );
        if noted {
            finish_cancelled(tree, &live, &traced, &[], libc::SIGINT);
            return;
        }
        // The program runs on and never stops for a `SIGINT`.
        let settled = Instant::now().checked_add(SETTLE).unwrap();
        while Instant::now() < settled {
            let known: Vec<pid_t> = tree.tracees.keys().copied().collect();
            for pid in known {
                if let Some(status) = pending_known(&live, pid) {
                    assert!(
                        !(libc::WIFSTOPPED(status) && libc::WSTOPSIG(status) == libc::SIGINT),
                        "the interrupt was sent again"
                    );
                    tree.handle(pid, status).unwrap();
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(shared_pending(root) & INTERRUPT_BIT, 0);
        assert!(!has_exited(root), "the program ended without a signal");
        escalation.escalate();
        kill_all(&live).unwrap();
        finish_cancelled(tree, &live, &traced, &[], libc::SIGKILL);
    }

    #[test]
    fn an_interrupt_that_an_exec_drops_reaches_the_new_program() {
        interrupt_dropped_by_exec(Disposition::Default, false);
    }

    #[test]
    fn a_caught_interrupt_is_not_sent_again_after_an_exec() {
        interrupt_dropped_by_exec(Disposition::Caught, false);
    }

    #[test]
    fn an_ignored_interrupt_is_not_sent_again_after_an_exec() {
        interrupt_dropped_by_exec(Disposition::Ignored, false);
    }

    #[test]
    fn an_interrupt_sent_to_one_thread_is_not_sent_again_after_an_exec() {
        interrupt_dropped_by_exec(Disposition::Default, true);
    }

    #[test]
    fn only_standard_signals_that_end_a_process_have_a_bit() {
        assert_eq!(signal_bit(libc::SIGINT), Some(INTERRUPT_BIT));
        assert_eq!(signal_bit(STANDARD_SIGNALS), Some(1 << 30));
        assert_eq!(signal_bit(0), None);
        assert_eq!(signal_bit(32), None);
        assert!(ends_by_default(libc::SIGTERM));
        assert!(!ends_by_default(libc::SIGCHLD));
        assert!(!ends_by_default(libc::SIGCONT));
        assert!(!ends_by_default(libc::SIGTSTP));
    }

    #[test]
    fn only_a_signal_known_to_end_the_process_from_another_process_is_noted() {
        let other = 7;
        let process = 9;
        let none = || Ok((0, 0));
        let int = libc::SIGINT;
        let user = libc::SI_USER;
        assert_eq!(
            note_bit(int, user, other, process, none()),
            Some(INTERRUPT_BIT)
        );
        // The kernel raises `SIGPIPE` and `SIGXFSZ` as the process's own `kill`.
        assert_eq!(note_bit(int, user, process, process, none()), None);
        assert_eq!(
            note_bit(libc::SIGPIPE, user, process, process, none()),
            None
        );
        // Sent to one thread alone.
        assert_eq!(note_bit(int, libc::SI_TKILL, other, process, none()), None);
        // Caught, ignored, or with dispositions that cannot be read.
        assert_eq!(
            note_bit(int, user, other, process, Ok((INTERRUPT_BIT, 0))),
            None
        );
        assert_eq!(
            note_bit(int, user, other, process, Ok((0, INTERRUPT_BIT))),
            None
        );
        let unreadable = || Err(io::Error::from_raw_os_error(libc::ESRCH));
        assert_eq!(note_bit(int, user, other, process, unreadable()), None);
        // A real-time signal, and one whose default action does not end the
        // process.
        assert_eq!(
            note_bit(libc::SIGRTMIN(), user, other, process, none()),
            None
        );
        assert_eq!(note_bit(libc::SIGCHLD, user, other, process, none()), None);
    }

    #[test]
    fn a_noted_signal_is_forgotten_when_its_thread_stops_again() {
        let traced = trace_gated_helper("dropped-default");
        let root = traced.root;
        let live = LiveProcesses::default();
        let escalation = Escalation::new().unwrap();
        let mut tree = Tree::new(root, &live, &escalation).unwrap();
        let (ready, status) =
            drive_until(&mut tree, &live, "sign that it is ready", |pid, status| {
                is_event_stop(status, libc::PTRACE_EVENT_SECCOMP)
                    && sys::registers(pid).is_ok_and(|registers| {
                        c_long::try_from(registers.orig_rax) == Ok(libc::SYS_chdir)
                    })
            });
        tree.handle(ready, status).unwrap();
        interrupt_all(&live).unwrap();
        let (taker, _) = drive_until(&mut tree, &live, "stop for the interrupt", |_, status| {
            libc::WIFSTOPPED(status)
                && libc::WSTOPSIG(status) == libc::SIGINT
                && sys::stop_event(status) == 0
        });
        let info = sys::signal_info(taker).unwrap().unwrap();
        tree.note_delivery(taker, libc::SIGINT, &info).unwrap();
        assert_eq!(tree.delivered.get(&root), Some(&INTERRUPT_BIT));
        // The taker survives the delivery, as when the process changed its action
        // after the loop read it, and stops again for a signal of its own.
        tree.resume(taker, 0).unwrap();
        // SAFETY: `tgkill` has no memory-safety requirements; the taker is a live
        // thread of the traced helper, which the loop has not collected.
        let ret = unsafe {
            libc::syscall(
                libc::SYS_tgkill,
                c_long::from(root),
                c_long::from(taker),
                c_long::from(libc::SIGWINCH),
            )
        };
        assert_eq!(ret, 0, "could not signal the taker");
        let (_, again) = drive_until(&mut tree, &live, "stop for SIGWINCH", |pid, status| {
            pid == taker && libc::WIFSTOPPED(status) && libc::WSTOPSIG(status) == libc::SIGWINCH
        });
        assert!(
            tree.delivered.contains_key(&root),
            "the note went too early"
        );
        tree.handle(taker, again).unwrap();
        assert!(tree.delivered.is_empty(), "the note outlived a later stop");
        assert!(tree.noters.is_empty(), "the taker stayed noted");
        escalation.escalate();
        kill_all(&live).unwrap();
        finish_cancelled(tree, &live, &traced, &[], libc::SIGKILL);
    }

    #[test]
    fn a_broken_pipe_is_not_noted() {
        let traced = trace_helper("broken-pipe");
        let root = traced.root;
        let live = LiveProcesses::default();
        let escalation = Escalation::new().unwrap();
        let mut tree = Tree::new(root, &live, &escalation).unwrap();
        let (taker, status) = drive_until(&mut tree, &live, "stop for SIGPIPE", |_, status| {
            libc::WIFSTOPPED(status)
                && libc::WSTOPSIG(status) == libc::SIGPIPE
                && sys::stop_event(status) == 0
        });
        let info = sys::signal_info(taker).unwrap().unwrap();
        // The kernel raises it as if the process had sent it to itself.
        assert_eq!(info.si_code, libc::SI_USER);
        // SAFETY: a signal with `SI_USER` carries the sender's process ID.
        assert_eq!(unsafe { info.si_pid() }, root);
        tree.note_delivery(taker, libc::SIGPIPE, &info).unwrap();
        assert!(tree.delivered.is_empty(), "the broken pipe was noted");
        tree.handle(taker, status).unwrap();
        finish_cancelled(tree, &live, &traced, &[], libc::SIGPIPE);
    }

    #[test]
    fn a_cloned_thread_never_joins_the_live_set() {
        let traced = trace_helper("clone");
        let live = LiveProcesses::default();
        let escalation = Escalation::new().unwrap();
        let mut tree = Tree::new(traced.root, &live, &escalation).unwrap();
        let (creator, status) = drive_until(&mut tree, &live, "clone event", |_, status| {
            is_event_stop(status, libc::PTRACE_EVENT_CLONE)
        });
        let created = message_pid(sys::event_message(creator).unwrap()).unwrap();
        tree.handle(creator, status).unwrap();
        assert!(tree.tracees.contains_key(&created));
        assert!(!lock(&live).unwrap().contains(created));
        assert_eq!(
            lock(&live).unwrap().processes,
            BTreeSet::from([traced.root])
        );
        assert_only_processes_are_live(&tree, &live);
        escalation.escalate();
        kill_all(&live).unwrap();
        finish_cancelled(tree, &live, &traced, &[created], libc::SIGKILL);
    }

    /// The session of the process `pid`, from its `/proc` stat file, or `None` once
    /// it is gone.
    fn session(pid: pid_t) -> Option<pid_t> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (_, rest) = stat.rsplit_once(')')?;
        rest.split_whitespace().nth(3)?.parse().ok()
    }

    /// Whether the process `pid` has exited within [`PATIENCE`], as
    /// [`has_exited`] says.
    fn exits(pid: pid_t) -> bool {
        let deadline = Instant::now().checked_add(PATIENCE).unwrap();
        while !has_exited(pid) {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
        true
    }

    /// How the thread that traces a helper ends in a test.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Ending {
        /// The thread returns, as the tracing thread does with an error.
        Returns,
        /// The thread panics.
        Panics,
    }

    /// What a test saw once the thread that traced a helper had ended, without any
    /// cleanup of its own: whether the first process is gone, whether its process
    /// descriptor collected it, and whether each output pipe reached its end.
    #[derive(Debug, PartialEq, Eq)]
    struct AfterTracer {
        /// Whether the first process is gone.
        exited: bool,
        /// Whether [`sys::reap`] collected the first process.
        reaped: bool,
        /// For each output pipe, whether its reader reached end of file.
        pipes: Vec<bool>,
    }

    /// What [`end_tracing_thread`] sees when the end of the tracing thread killed
    /// the whole tree.
    fn all_ended() -> AfterTracer {
        AfterTracer {
            exited: true,
            reaped: true,
            pipes: vec![true, true],
        }
    }

    /// Run `on_tracer` on a new thread that traces the helper `mode`, with the
    /// helper's first process, then let the thread end as `ending` says, with
    /// nothing killed, signaled or collected by the test or by kizz: the end of the
    /// tracing thread is the cleanup of last resort. Return what `on_tracer`
    /// returned and what [`AfterTracer`] lists, each wait bounded by [`PATIENCE`],
    /// so a tree left behind fails the test instead of hanging it.
    ///
    /// An unrelated child of the test process, started before the helper, must
    /// still run afterwards: the cleanup signals no process ID.
    fn end_tracing_thread<R: Send + 'static>(
        mode: &'static str,
        ending: Ending,
        on_tracer: impl FnOnce(pid_t) -> R + Send + 'static,
    ) -> (R, AfterTracer) {
        let mut unrelated = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let (sender, receiver) = mpsc::channel();
        let tracer = thread::spawn(move || {
            // This thread starts the helper, so it is the helper's tracer.
            let Traced {
                root,
                handle,
                finished,
                _report: report,
                ..
            } = trace_helper(mode);
            let result = on_tracer(root);
            sender.send((result, root, handle, finished, report)).ok();
            if ending == Ending::Panics {
                panic::resume_unwind(Box::new("the tracing thread failed"));
            }
        });
        let (result, root, handle, finished, report) = receiver
            .recv_timeout(PATIENCE)
            .expect("the tracing thread did not end");
        assert_eq!(tracer.join().is_err(), ending == Ending::Panics);
        // Collected on a thread of its own, so a first process that the end of its
        // tracing thread left alive fails the test instead of hanging it.
        let (reaped_sender, reaped) = mpsc::channel();
        thread::spawn(move || reaped_sender.send(sys::reap(&handle).is_ok()).ok());
        let reaped = reaped.recv_timeout(PATIENCE).unwrap_or(false);
        let exited = has_exited(root);
        let pipes = (0..2)
            .map(|_| finished.recv_timeout(PATIENCE).unwrap_or(false))
            .collect();
        drop(report);
        assert!(
            unrelated.try_wait().unwrap().is_none(),
            "the cleanup reached an unrelated child of the process"
        );
        unrelated.kill().unwrap();
        unrelated.wait().unwrap();
        (result, AfterTracer {
            exited,
            reaped,
            pipes,
        })
    }

    /// The end of the tracing thread kills a process that left the first process's
    /// session and process group and waits in a `ptrace` stop that its tracer
    /// already collected, which no wait reports again, and the first process,
    /// which its descriptor then collects; both output pipes end. The cleanup reads
    /// no `/proc`, needs no live set, and signals no ID, so neither an unreadable
    /// `/proc` nor a missing task status can keep it from ending.
    #[test]
    fn the_end_of_the_tracing_thread_kills_an_escaped_process_in_a_collected_stop() {
        let ((child, escaped, reported_again), after) =
            end_tracing_thread("escape", Ending::Returns, |root| {
                let live = LiveProcesses::default();
                let escalation = Escalation::new().unwrap();
                let mut tree = Tree::new(root, &live, &escalation).unwrap();
                let (child, status) = drive_until(
                    &mut tree,
                    &live,
                    "call of the escaped process",
                    |pid, status| {
                        pid != root
                            && is_event_stop(status, libc::PTRACE_EVENT_SECCOMP)
                            && sys::registers(pid).is_ok_and(|registers| {
                                c_long::try_from(registers.orig_rax) == Ok(libc::SYS_chdir)
                            })
                    },
                );
                assert!(libc::WIFSTOPPED(status), "{status}");
                // The loop took the stop, which collected it, and never resumes it.
                let reported_again = sys::pending(child).unwrap();
                (child, session(child) == Some(child), reported_again)
            });
        assert!(
            escaped,
            "the child did not leave the session of the first process"
        );
        assert_eq!(
            reported_again, None,
            "the collected stop was reported again"
        );
        assert!(
            exits(child),
            "the escaped process in a collected stop survived"
        );
        assert_eq!(after, all_ended());
    }

    /// A panic on the tracing thread, while the first process waits in a stop that
    /// the thread collected, kills the tree in the same way, and the panic reaches
    /// the thread's caller.
    #[test]
    fn a_panic_on_the_tracing_thread_kills_the_tree_that_waits_for_it() {
        let (stopped, after) = end_tracing_thread("clone", Ending::Panics, |root| {
            libc::WIFSTOPPED(sys::wait_for(root).unwrap())
        });
        assert!(stopped, "the first process did not stop");
        assert_eq!(after, all_ended());
    }

    /// The end of the tracing thread kills a process in which a thread that did not
    /// lead it ran `exec`, which released that thread's former ID, without
    /// signaling either ID: the process, now `sleep`, is gone.
    #[test]
    fn the_end_of_the_tracing_thread_kills_a_process_after_a_non_leader_exec() {
        let (released, after) = end_tracing_thread("thread-exec", Ending::Returns, |root| {
            let live = LiveProcesses::default();
            let escalation = Escalation::new().unwrap();
            let mut tree = Tree::new(root, &live, &escalation).unwrap();
            let (runner, _) = drive_until(
                &mut tree,
                &live,
                "exec from a thread that does not lead its process",
                |pid, status| {
                    is_event_stop(status, libc::PTRACE_EVENT_EXEC)
                        && sys::event_message(pid)
                            .and_then(message_pid)
                            .is_ok_and(|former| former != pid)
                },
            );
            let former = message_pid(sys::event_message(runner).unwrap()).unwrap();
            runner == root && !Path::new(&format!("/proc/{root}/task/{former}")).exists()
        });
        assert!(released, "the exec did not release the former ID");
        assert_eq!(after, all_ended());
    }

    /// A first process that cannot enter the live set, because the set stays
    /// locked, is an error at once, and the tracing thread's end, which the error
    /// brings, kills the tree. The test holds the set itself, on the tracing
    /// thread, where `Mutex::lock` would panic or wait for good.
    #[test]
    fn a_first_process_that_cannot_enter_the_live_set_is_an_error_and_the_end_kills_it() {
        let (message, after) = end_tracing_thread("fork", Ending::Returns, |root| {
            let live = LiveProcesses::default();
            let held = lock(&live).unwrap();
            let tracked = track_root_within(&live, root, LIVE_SET_PATIENCE);
            drop(held);
            assert!(lock(&live).unwrap().is_empty());
            tracked.map_or_else(|error| error.to_string(), |()| String::new())
        });
        assert!(
            message.starts_with("could not lock the live processes of the traced tree"),
            "{message}"
        );
        assert_eq!(after, all_ended());
    }

    /// A first process that enters the live set is in it, as the set's first
    /// process, and stays alive until the tracing thread ends.
    #[test]
    fn a_first_process_that_enters_the_live_set_lives_until_the_tracing_thread_ends() {
        let (alive, after) = end_tracing_thread("fork", Ending::Returns, |root| {
            let live = LiveProcesses::default();
            track_root_within(&live, root, LIVE_SET_PATIENCE).unwrap();
            assert_eq!(lock(&live).unwrap().processes, BTreeSet::from([root]));
            assert_eq!(lock(&live).unwrap().first(), Some(root));
            !has_exited(root)
        });
        assert!(alive, "the first process did not live");
        assert_eq!(after, all_ended());
    }

    /// A watchdog that cannot lock the live set asks the tracing thread to end the
    /// run, and asks again until the loop has ended, so a wake that arrives while
    /// the thread does not wait yet is not lost: the wait that starts after it ends
    /// at once. The watchdog then returns the set's error, and the escalation is
    /// set.
    #[test]
    fn a_watchdog_that_cannot_lock_the_live_set_ends_a_wait_that_starts_after_its_wake() {
        let ((waited, watched, escalated), after) =
            end_tracing_thread("fork", Ending::Returns, |_| {
                let live = LiveProcesses::default();
                let escalation = Escalation::new().unwrap();
                let cancel = Cancellation::new();
                cancel.cancel();
                let held = lock(&live).unwrap();
                let (done_sender, done) = mpsc::channel::<()>();
                let (live, escalation, cancel) = (&live, &escalation, &cancel);
                let (waited, watched) = thread::scope(|scope| {
                    let watchdog = scope
                        .spawn(move || watch(live, cancel, escalation, &done, LIVE_SET_PATIENCE));
                    // The wakes arrive while this thread sleeps, which goes on
                    // after each of them, and does not wait for the tree.
                    let deadline = Instant::now().checked_add(PATIENCE).unwrap();
                    while !escalation.is_ended() {
                        assert!(
                            Instant::now() < deadline,
                            "the watchdog never asked the run to end"
                        );
                        thread::sleep(Duration::from_millis(1));
                    }
                    thread::sleep(Duration::from_millis(20));
                    let waited = sys::wait_pending(&|| escalation.is_ended())
                        .map(|change| change.map(|(pid, _)| pid))
                        .map_err(|error| error.to_string());
                    drop(done_sender);
                    let watched = watchdog.join().unwrap().map_err(|error| error.to_string());
                    (waited, watched)
                });
                drop(held);
                (waited, watched, escalation.is_escalated())
            });
        assert_eq!(
            waited,
            Err(sys::stopped_waiting().to_string()),
            "the wait did not end"
        );
        let watched = watched.unwrap_err();
        assert!(
            watched.starts_with("could not lock the live processes of the traced tree"),
            "{watched}"
        );
        assert!(escalated, "the escalation was not set");
        assert_eq!(after, all_ended());
    }

    /// The first process's ID and its child's, which the helper mode `escape-exit`
    /// writes to `marker`, once it has.
    fn read_marker(marker: &Path) -> (pid_t, pid_t) {
        let deadline = Instant::now().checked_add(PATIENCE).unwrap();
        loop {
            let ids = fs::read_to_string(marker).ok().and_then(|text| {
                let (root, child) = text.split_once(' ')?;
                Some((root.parse().ok()?, child.parse().ok()?))
            });
            if let Some(ids) = ids {
                return ids;
            }
            assert!(Instant::now() < deadline, "the helper wrote no marker");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// A whole run whose first process has exited and been collected, while a
    /// process that left its session waits, blocked, with no stop for the tracer:
    /// the test then holds the live set and cancels. The watchdog cannot lock the
    /// set, so it asks the tracing thread to end, which wakes the loop from its
    /// wait; the run returns the set's error at once, the end of the tracing thread
    /// has killed the escaped process, and both output pipes have ended, since the
    /// run waited for its readers. An unrelated child of the test process still
    /// runs: nothing signaled a process group or an ID.
    #[test]
    fn a_watchdog_that_cannot_lock_the_live_set_ends_the_run_and_its_escaped_process() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let mut request = helper("escape-exit");
        request.env.insert(
            OsString::from(MARKER_VARIABLE),
            marker.clone().into_os_string(),
        );
        let mut unrelated = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let program = Program::prepare(&request).unwrap();
            let filter = filter::program().unwrap();
            let (child_stdio, tracer_stdio) = capture::pipes(&request, None).unwrap();
            let (report, report_write) = sys::pipe().unwrap();
            let live = LiveProcesses::default();
            let cancel = Cancellation::new();
            let launch = Launch {
                request: &request,
                program: &program,
                filter: &filter,
                stdio: child_stdio,
                stdin_file: None,
                report: report_write,
            };
            let (release, released) = mpsc::channel::<()>();
            let (live, cancel, marker) = (&live, &cancel, &marker);
            let (supervised, child) = thread::scope(|scope| {
                let holder = scope.spawn(move || {
                    let (root, child) = read_marker(marker);
                    // The loop has collected the first process, and the child has
                    // left its session.
                    let deadline = Instant::now().checked_add(PATIENCE).unwrap();
                    while Path::new(&format!("/proc/{root}")).exists()
                        || session(child) != Some(child)
                    {
                        assert!(Instant::now() < deadline, "the helper did not settle");
                        thread::sleep(Duration::from_millis(1));
                    }
                    let held = lock(live).unwrap();
                    cancel.cancel();
                    released.recv().ok();
                    drop(held);
                    child
                });
                let supervised =
                    supervise(launch, tracer_stdio, None, cancel, live, LIVE_SET_PATIENCE);
                release.send(()).ok();
                (supervised, holder.join().ok())
            });
            drop(report);
            let supervised = supervised.map(|supervised| {
                (
                    supervised
                        .followed
                        .map(|_| ())
                        .map_err(|error| error.to_string()),
                    supervised.streams.is_ok(),
                )
            });
            sender.send((supervised, child)).ok();
        });
        let (supervised, child) = receiver
            .recv_timeout(PATIENCE.saturating_mul(2))
            .expect("the run did not end");
        let (followed, streams) = supervised.unwrap();
        let message = followed.unwrap_err();
        assert!(
            message.starts_with("could not lock the live processes of the traced tree"),
            "{message}"
        );
        assert!(streams, "an output pipe did not end");
        let child = child.expect("the test did not hold the live set");
        assert!(exits(child), "the escaped process survived");
        assert!(
            unrelated.try_wait().unwrap().is_none(),
            "the cleanup reached an unrelated child of the process"
        );
        unrelated.kill().unwrap();
        unrelated.wait().unwrap();
    }

    /// A child of the test that counts the `SIGTERM`s it receives: a shell that
    /// writes `TERM` to its standard output for each one, after it wrote `ready`
    /// once its trap was set. Dropping it kills and collects the child.
    struct CountingChild {
        /// The shell, a child of the test that the test alone collects.
        child: Child,
        /// Its process ID.
        pid: pid_t,
        /// The lines that it writes, after `ready`.
        lines: mpsc::Receiver<String>,
    }

    impl CountingChild {
        /// Start the child, with an explicit environment, and wait until its trap
        /// is set.
        fn start() -> Self {
            let mut child = Command::new("/bin/sh")
                .args([
                    "-c",
                    "trap 'echo TERM' TERM; echo ready; while :; do sleep 0.01; done",
                ])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let pid = pid_t::try_from(child.id()).unwrap();
            let stdout = child.stdout.take().unwrap();
            let (sender, lines) = mpsc::channel();
            thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if sender.send(line).is_err() {
                        break;
                    }
                }
            });
            let counting = Self { child, pid, lines };
            assert_eq!(
                counting.lines.recv_timeout(PATIENCE).as_deref(),
                Ok("ready"),
                "the child did not set its trap"
            );
            counting
        }

        /// Assert that the child receives exactly `count` more `SIGTERM`s: each
        /// one within the test's patience, and no other within [`SETTLE`].
        fn assert_received(
            &self,
            count: usize,
            who: &str,
        ) {
            for _ in 0..count {
                assert_eq!(
                    self.lines.recv_timeout(PATIENCE).as_deref(),
                    Ok("TERM"),
                    "{who} did not receive the signal"
                );
            }
            assert_eq!(
                self.lines.recv_timeout(SETTLE).ok(),
                None,
                "{who} received one signal too many"
            );
        }
    }

    impl Drop for CountingChild {
        /// Kill and collect the child, which the test has not collected before.
        fn drop(&mut self) {
            drop(self.child.kill());
            drop(self.child.wait());
        }
    }

    /// A forwarded signal goes to the first process while the live set knows it,
    /// and no other process; once the loop has collected the first process's end,
    /// it goes once to every live process, also to a later process of the tree
    /// under the first process's former ID, which the live set never takes for the
    /// first process (Audit 1's P1).
    ///
    /// The test replays the live set's notes as the loop makes them, at the start,
    /// when it adopts a process, and when it collects an end, with two children of
    /// its own, one under the ID that the first process had. So it needs no real
    /// reuse of an ID, and it signals only its own live children, which it has not
    /// collected.
    #[test]
    fn a_forwarded_signal_never_takes_a_later_process_under_the_first_id_for_the_first() {
        let first = CountingChild::start();
        let other = CountingChild::start();
        let live = LiveProcesses::default();
        track_root_within(&live, first.pid, LIVE_SET_PATIENCE).unwrap();
        lock(&live).unwrap().enter(other.pid);
        signal_first(&live, libc::SIGTERM, LIVE_SET_PATIENCE).unwrap();
        first.assert_received(1, "the first process");
        other.assert_received(0, "another process, while the first lives,");
        // The loop collects the first process's end, and Linux gives its ID to a
        // later process of the tree, which the loop adopts.
        lock(&live).unwrap().ended(first.pid);
        lock(&live).unwrap().enter(first.pid);
        assert_eq!(lock(&live).unwrap().first(), None);
        assert_eq!(
            lock(&live).unwrap().processes,
            BTreeSet::from([first.pid, other.pid])
        );
        signal_first(&live, libc::SIGTERM, LIVE_SET_PATIENCE).unwrap();
        first.assert_received(1, "the later process under the first process's ID");
        other.assert_received(1, "another process, after the first ended,");
    }

    /// The run's exit status is the first process's own end, and the end of a later
    /// process of the tree under the same ID never sets or replaces it, with or
    /// without the process tree; with it, each of the two processes keeps its own
    /// status (Audit 1's P3).
    ///
    /// The test replays, through the loop's handling of creation events and exits,
    /// and the live set's notes as the loop collects each end, a first process that
    /// forks a child and exits with code 3, and a later process that the child
    /// forks under the first process's ID, which `SIGKILL` ends. So it needs no
    /// real reuse of an ID.
    #[test]
    fn a_later_process_under_the_first_id_never_sets_the_exit_status_of_the_run() {
        // IDs above Linux's largest process ID, 2^22, so they name no process; the
        // loop's handling of a fork event and of an exit makes no system call.
        const FIRST: pid_t = 5_000_001;
        const CHILD: pid_t = 5_000_002;
        // The wait status of an exit with code 3, which the second byte holds.
        const EXITED_3: c_int = 0x0300;
        // The wait status of an end by `SIGKILL`, which the low bits hold.
        const KILLED: c_int = libc::SIGKILL;
        // The wait status of an exit with code 0.
        const EXITED_0: c_int = 0;
        for keep_tree in [false, true] {
            let live = LiveProcesses::default();
            let escalation = Escalation::new().unwrap();
            let mut tree = Tree::new(FIRST, &live, &escalation).unwrap();
            if keep_tree {
                tree.keep_processes(&helper("none"));
            }
            tree.created(FIRST, CHILD, libc::PTRACE_EVENT_FORK).unwrap();
            lock(&live).unwrap().ended(FIRST);
            tree.handle(FIRST, EXITED_3).unwrap();
            tree.created(CHILD, FIRST, libc::PTRACE_EVENT_FORK).unwrap();
            assert_eq!(lock(&live).unwrap().first(), None);
            lock(&live).unwrap().ended(FIRST);
            tree.handle(FIRST, KILLED).unwrap();
            lock(&live).unwrap().ended(CHILD);
            tree.handle(CHILD, EXITED_0).unwrap();
            assert!(lock(&live).unwrap().is_empty());
            assert_eq!(
                tree.outcome.termination,
                Some(Termination::Exited(3)),
                "with the process tree: {keep_tree}"
            );
            let Some(processes) = tree.processes.take() else {
                assert!(!keep_tree, "the loop kept no process tree");
                continue;
            };
            assert!(
                keep_tree,
                "the loop kept a process tree it was not asked for"
            );
            let shape: Vec<(u32, Option<u32>, Option<Termination>)> = processes
                .into_tree()
                .processes
                .iter()
                .map(|process| (process.number, process.pid, process.status))
                .collect();
            assert_eq!(shape, [
                (1, Some(5_000_001), Some(Termination::Exited(3))),
                (2, Some(5_000_002), Some(Termination::Exited(0))),
                (
                    3,
                    Some(5_000_001),
                    Some(Termination::Signaled(libc::SIGKILL))
                ),
            ]);
        }
    }

    /// The non-native network calls are the four checked calls on the 32-bit
    /// interface, through `socketcall` or directly, and by their x32 numbers;
    /// other calls, other `socketcall` operations and other interfaces are not.
    #[test]
    fn non_native_network_calls_are_told_by_their_numbers() {
        use super::non_native_network_call as call;
        let i386 = filter::DATA_FOREIGN_ARCH;
        let x32 = filter::DATA_X32;
        let bit = libc::c_ulong::from(filter::X32_SYSCALL_BIT);
        assert_eq!(call(i386, 102, 3), Some("connect"));
        assert_eq!(call(i386, 102, 11), Some("sendto"));
        assert_eq!(call(i386, 102, 16), Some("sendmsg"));
        assert_eq!(call(i386, 102, 20), Some("sendmmsg"));
        assert_eq!(call(i386, 102, 1), None);
        assert_eq!(call(i386, 362, 0), Some("connect"));
        assert_eq!(call(i386, 369, 0), Some("sendto"));
        assert_eq!(call(i386, 370, 0), Some("sendmsg"));
        assert_eq!(call(i386, 345, 0), Some("sendmmsg"));
        assert_eq!(call(i386, 4, 0), None);
        assert_eq!(call(x32, bit + 42, 0), Some("connect"));
        assert_eq!(call(x32, bit + 44, 0), Some("sendto"));
        assert_eq!(call(x32, bit + 518, 0), Some("sendmsg"));
        assert_eq!(call(x32, bit + 538, 0), Some("sendmmsg"));
        assert_eq!(call(x32, bit + 39, 0), None);
        assert_eq!(call(filter::DATA_TRACKED, 42, 0), None);
    }

    /// A run whose redirect gave no UDP endpoint, as one that redirected
    /// nothing or only TCP, makes no pending receive call; once it has a UDP
    /// endpoint, receives wait for their exit, and a source at that endpoint,
    /// also mapped into IPv6, names the endpoint's server, while another port
    /// or a TCP endpoint names nothing.
    #[test]
    fn receives_wait_for_their_exit_only_once_the_run_has_a_udp_endpoint() {
        const FIRST: pid_t = 5_000_011;
        let live = LiveProcesses::default();
        let escalation = Escalation::new().unwrap();
        let mut tree = Tree::new(FIRST, &live, &escalation).unwrap();
        let endpoint: SocketAddr = "127.0.0.1:5353".parse().unwrap();
        let server: SocketAddr = "192.0.2.1:53".parse().unwrap();
        assert!(!tree.awaits_receives());
        tree.endpoints.insert((Protocol::Tcp, endpoint), server);
        assert!(!tree.awaits_receives());
        assert_eq!(tree.udp_server(endpoint), None);
        tree.endpoints.insert((Protocol::Udp, endpoint), server);
        assert!(tree.awaits_receives());
        assert_eq!(tree.udp_server(endpoint), Some(server));
        let mapped: SocketAddr = "[::ffff:127.0.0.1]:5353".parse().unwrap();
        assert_eq!(tree.udp_server(mapped), Some(server));
        let other: SocketAddr = "127.0.0.1:5354".parse().unwrap();
        assert_eq!(tree.udp_server(other), None);
    }

    /// A server is written in the family of the source that it replaces.
    #[test]
    fn a_server_is_written_in_the_family_of_the_source() {
        let v4: SocketAddr = "192.0.2.1:53".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::1]:53".parse().unwrap();
        let mapped: SocketAddr = "[::ffff:192.0.2.1]:53".parse().unwrap();
        let source_v4: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let source_v6: SocketAddr = "[::1]:9".parse().unwrap();
        assert_eq!(in_family(v4, source_v4), Some(v4));
        assert_eq!(in_family(v6, source_v6), Some(v6));
        assert_eq!(in_family(v4, source_v6), Some(mapped));
        assert_eq!(in_family(mapped, source_v4), Some(v4));
        assert_eq!(in_family(v6, source_v4), None);
    }

    /// The original bytes of a patch name an IPv4 or IPv6 address and port;
    /// another family or too few bytes name none.
    #[test]
    fn socket_address_bytes_name_their_address() {
        let mut v4 = vec![0_u8; 16];
        v4[..2].copy_from_slice(&u16::try_from(libc::AF_INET).unwrap().to_ne_bytes());
        v4[2..4].copy_from_slice(&53_u16.to_be_bytes());
        v4[4..8].copy_from_slice(&[192, 0, 2, 1]);
        assert_eq!(
            ip_socket_address(&v4),
            Some("192.0.2.1:53".parse().unwrap())
        );
        let mut v6 = vec![0_u8; 28];
        v6[..2].copy_from_slice(&u16::try_from(libc::AF_INET6).unwrap().to_ne_bytes());
        v6[2..4].copy_from_slice(&53_u16.to_be_bytes());
        v6[23] = 1;
        assert_eq!(ip_socket_address(&v6), Some("[::1]:53".parse().unwrap()));
        assert_eq!(ip_socket_address(&v4[..6]), None);
        let mut unix = v4.clone();
        unix[..2].copy_from_slice(&u16::try_from(libc::AF_UNIX).unwrap().to_ne_bytes());
        assert_eq!(ip_socket_address(&unix), None);
    }

    /// `connect` and a `sendto` with an address name the range of their
    /// argument, whatever it holds; a `sendto` without one, and any other
    /// call, name none.
    #[test]
    fn calls_name_the_range_of_their_socket_address() {
        // SAFETY: all zero bytes are valid registers.
        let mut registers: libc::user_regs_struct = unsafe { std::mem::zeroed() };
        registers.rsi = 0x1000;
        registers.rdx = 16;
        registers.r8 = 0x2000;
        registers.r9 = 0x1_0000_0080;
        let thread = sys::Thread(0);
        assert_eq!(named_ranges("connect", &registers, &thread), [(0x1000, 16)]);
        assert_eq!(named_ranges("sendto", &registers, &thread), [(0x2000, 128)]);
        registers.r8 = 0;
        assert_eq!(named_ranges("sendto", &registers, &thread), []);
        assert_eq!(named_ranges("openat", &registers, &thread), []);
    }

    /// The ID of this process, as a thread ID whose `/proc` entries it can read.
    fn this_process() -> pid_t {
        pid_t::try_from(std::process::id()).unwrap()
    }

    /// `socket_file` gives the numbers of a socket file, and fails for a
    /// regular file, a symbolic link to a socket, which it does not follow, and
    /// a path that names nothing: none of them can be recorded or matched as
    /// one of the tree's own sockets.
    #[test]
    fn only_a_socket_file_is_a_socket_file() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("socket");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let regular = dir.path().join("regular");
        fs::write(&regular, b"").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&socket, &link).unwrap();
        let pid = this_process();
        let metadata = fs::symlink_metadata(&socket).unwrap();
        let path = |name: &Path| AbsolutePath::new(name).unwrap();
        assert_eq!(
            socket_file(pid, &path(&socket)).unwrap(),
            (metadata.dev(), metadata.ino())
        );
        for not_socket in [&regular, &link] {
            assert_eq!(
                socket_file(pid, &path(not_socket))
                    .unwrap_err()
                    .raw_os_error(),
                Some(libc::ENOTSOCK),
                "{}",
                not_socket.display()
            );
        }
        assert_eq!(
            socket_file(pid, &path(&dir.path().join("missing")))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ENOENT)
        );
    }

    /// `network_namespace` gives the numbers of the thread's network
    /// namespace file.
    #[test]
    fn the_network_namespace_of_a_thread_is_read() {
        let metadata = fs::metadata("/proc/self/ns/net").unwrap();
        assert_eq!(
            network_namespace(this_process()).unwrap(),
            (metadata.dev(), metadata.ino())
        );
    }

    /// An abstract name is the tree's own only in the network namespace in
    /// which the tree bound it: not in another namespace, not when the
    /// connecting thread's namespace cannot be read, and the namespace is not
    /// read for a name that the tree never bound.
    #[test]
    fn an_own_abstract_name_is_keyed_by_its_network_namespace() {
        let names = BTreeSet::from([((1, 2), b"own".to_vec())]);
        assert!(own_abstract(&names, b"own", || Ok((1, 2))));
        assert!(!own_abstract(&names, b"own", || Ok((1, 3))));
        assert!(!own_abstract(&names, b"own", || {
            Err(io::Error::from_raw_os_error(libc::ENOENT))
        }));
        assert!(!own_abstract(&names, b"other", || {
            panic!("the namespace of a name that was never bound is read")
        }));
    }

    /// A refusal that cannot be applied is denied in a network mode that
    /// checks, and a Unix socket refusal in every mode; another refusal under
    /// `AllowAll` network lets the call run, as before.
    #[test]
    fn a_unix_socket_refusal_fails_closed_in_every_network_mode() {
        for checks in [false, true] {
            assert!(refusal_fails_closed(checks, RefusalKind::UnixSocket));
        }
        assert!(refusal_fails_closed(true, RefusalKind::ResolverSocket));
        assert!(!refusal_fails_closed(false, RefusalKind::ResolverSocket));
    }
}
