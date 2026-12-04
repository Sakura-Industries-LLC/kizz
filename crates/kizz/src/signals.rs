// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The signal handling that `kizz execute` and the interactive commands of
//! `kizz run` share ("Interactive tasks", "Observing any command with
//! `kizz execute`").
//!
//! Both read, when their command starts, which of `SIGINT`, `SIGQUIT`, `SIGTERM`
//! and `SIGHUP` are ignored ([`not_ignored`]). A signal that is ignored stays so,
//! for kizz and for the command, and kizz never forwards it, as a shell keeps a
//! signal that was ignored when it started. While the command runs, kizz drops
//! `SIGINT` and `SIGQUIT`, which the terminal delivers to the command itself, and
//! forwards `SIGTERM` and `SIGHUP` to it through [`Cancellation::forward`].
//!
//! `kizz run` handles them only for a task marked `interactive=true`, through an
//! [`InteractiveSignals`] that its step events open and close around each command
//! marked interactive. Outside such a command, `SIGINT` cancels the run as it
//! does for every task, and `SIGQUIT`, `SIGTERM` and `SIGHUP` act as their
//! default action, as they do in every other task. After a forwarded `SIGTERM` or
//! `SIGHUP`, the run is cancelled once the command has ended, so nothing new
//! starts, and `kizz run` exits with the status of an interrupted run.

use std::{
    ffi::c_int,
    mem, ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use kizz_trace::{Cancellation, Signal};
use signal_hook::{
    consts::{FORBIDDEN, SIGHUP, SIGINT, SIGQUIT, SIGTERM},
    low_level,
};

use crate::build::SIGNAL_LIMIT;

/// The signals that kizz handles while a command that keeps the terminal runs,
/// unless they were ignored when it started: `SIGINT` and `SIGQUIT`, which it
/// drops, and `SIGTERM` and `SIGHUP`, which it forwards.
pub(crate) const HANDLED: [c_int; 4] = [SIGINT, SIGQUIT, SIGTERM, SIGHUP];

/// Whether `signal` is ignored in this process: its action is `SIG_IGN`. A signal
/// whose action cannot be read counts as not ignored.
pub(crate) fn is_ignored(signal: c_int) -> bool {
    // SAFETY: an all-zero `sigaction` is a valid value of the plain C structure.
    let mut action: libc::sigaction = unsafe { mem::zeroed() };
    // SAFETY: with a null new action, `sigaction` only writes the current action of
    // `signal` into `action`, which is valid for writing, and changes nothing.
    let read = unsafe { libc::sigaction(signal, ptr::null(), &raw mut action) };
    read == 0 && action.sa_sigaction == libc::SIG_IGN
}

/// The signals of [`HANDLED`] that are not ignored now.
pub(crate) fn not_ignored() -> Vec<c_int> {
    HANDLED
        .into_iter()
        .filter(|signal| !is_ignored(*signal))
        .collect()
}

/// `Ok` for a signal that `signal_hook` accepts, which would otherwise panic on
/// it ("Kizz never panics").
///
/// # Errors
///
/// A message for a signal that is forbidden or out of `signal_hook`'s range.
pub(crate) fn check_signal(signal: c_int) -> Result<(), String> {
    if signal <= 0 || signal >= SIGNAL_LIMIT || FORBIDDEN.contains(&signal) {
        Err(format!("signal {signal} cannot be handled"))
    } else {
        Ok(())
    }
}

/// What the signal handlers of an interactive task and the step events of
/// `kizz run` share, with atomic operations only, so the handlers may use it.
#[derive(Debug, Default)]
struct Shared {
    /// Whether a command marked interactive runs.
    running: AtomicBool,
    /// Whether a `SIGINT` arrived while such a command ran, which the thread that
    /// handles Ctrl-C has not seen yet.
    dropped: AtomicBool,
    /// Whether a `SIGTERM` or `SIGHUP` was forwarded to such a command, so the run
    /// ends once it has ended.
    terminated: AtomicBool,
}

/// The state of the signals of `kizz run` around the commands marked interactive,
/// shared by its signal handlers, the thread that handles Ctrl-C, and its step
/// events. Clones share it. Without [`InteractiveSignals::install`], no command
/// is ever marked running, and Ctrl-C cancels the run as in every task.
#[derive(Debug, Clone, Default)]
pub(crate) struct InteractiveSignals {
    /// The shared flags.
    shared: Arc<Shared>,
}

impl InteractiveSignals {
    /// A state in which no interactive command runs.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Install the handlers of an interactive task, which forward through
    /// `cancel`, as the module's documentation says: `SIGINT` is noted while an
    /// interactive command runs, for [`InteractiveSignals::takes_interrupt`], and
    /// each of `SIGQUIT`, `SIGTERM` and `SIGHUP` that is not ignored now is
    /// dropped, forwarded, or given its default action. The handlers stay until
    /// kizz exits; outside an interactive command they act as if there were none.
    ///
    /// # Errors
    ///
    /// A message when a signal cannot be handled.
    pub(crate) fn install(
        &self,
        cancel: &Cancellation,
    ) -> Result<(), String> {
        for signal in not_ignored().into_iter().chain([SIGINT]) {
            check_signal(signal)?;
        }
        let shared = Arc::clone(&self.shared);
        // SAFETY: the action runs in a signal handler and only loads and stores
        // atomic flags, which is async-signal-safe.
        unsafe {
            low_level::register(SIGINT, move || {
                if shared.running.load(Ordering::SeqCst) {
                    shared.dropped.store(true, Ordering::SeqCst);
                }
            })
        }
        .map_err(|error| error.to_string())?;
        for signal in not_ignored() {
            if signal == SIGINT {
                continue;
            }
            let shared = Arc::clone(&self.shared);
            let cancellation = cancel.clone();
            let forwarded = match signal {
                SIGTERM => Some(Signal::Terminate),
                SIGHUP => Some(Signal::Hangup),
                _ => None,
            };
            // SAFETY: the action runs in a signal handler and uses only atomic
            // operations, `Cancellation::forward` among them, which is documented
            // as usable from a signal handler, and `emulate_default_handler`,
            // which is async-signal-safe.
            unsafe {
                low_level::register(signal, move || {
                    if shared.running.load(Ordering::SeqCst) {
                        if let Some(forwarded) = forwarded {
                            cancellation.forward(forwarded);
                            shared.terminated.store(true, Ordering::SeqCst);
                        }
                    } else {
                        // Its default action, as in every task outside an
                        // interactive command; nothing is left to do when it fails.
                        drop(low_level::emulate_default_handler(signal));
                    }
                })
            }
            .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    /// Note that a command marked interactive starts.
    pub(crate) fn started(&self) {
        self.shared.running.store(true, Ordering::SeqCst);
    }

    /// Note that the command marked interactive ended, and cancel the run through
    /// `cancel` when a `SIGTERM` or `SIGHUP` was forwarded to it, so nothing new
    /// starts.
    pub(crate) fn finished(
        &self,
        cancel: &Cancellation,
    ) {
        self.shared.running.store(false, Ordering::SeqCst);
        if self.shared.terminated.load(Ordering::SeqCst) {
            cancel.cancel();
        }
    }

    /// Whether a `SIGINT` that the thread that handles Ctrl-C sees cancels the run:
    /// not while a command marked interactive runs, and not when it arrived while
    /// one ran.
    pub(crate) fn takes_interrupt(&self) -> bool {
        let dropped = self.shared.dropped.swap(false, Ordering::SeqCst);
        !dropped && !self.shared.running.load(Ordering::SeqCst)
    }
}

/// Unit tests of the shared state of the signals.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use std::sync::atomic::Ordering;

    use kizz_trace::Cancellation;
    use signal_hook::consts::{SIGKILL, SIGTERM};

    use super::{InteractiveSignals, SIGNAL_LIMIT, check_signal};

    /// Ctrl-C cancels unless an interactive command runs or ran when it arrived;
    /// the end of such a command cancels the run only after a forwarded signal.
    #[test]
    fn interrupts_follow_the_interactive_command() {
        let signals = InteractiveSignals::new();
        let cancel = Cancellation::new();
        assert!(signals.takes_interrupt());
        signals.started();
        assert!(!signals.takes_interrupt());
        signals.shared.dropped.store(true, Ordering::SeqCst);
        signals.finished(&cancel);
        assert!(!signals.takes_interrupt());
        assert!(signals.takes_interrupt());
        assert!(!cancel.is_cancelled());
        signals.started();
        signals.shared.terminated.store(true, Ordering::SeqCst);
        signals.finished(&cancel);
        assert!(cancel.is_cancelled());
    }

    /// Only signals that `signal_hook` accepts are handled.
    #[test]
    fn forbidden_signals_are_refused() {
        assert!(check_signal(SIGTERM).is_ok());
        for signal in [SIGKILL, 0, -1, SIGNAL_LIMIT] {
            assert!(check_signal(signal).is_err(), "{signal}");
        }
    }
}
