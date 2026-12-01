// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The kizz fetch interface.
//!
//! Kizz reads two kinds of asset over the network itself: Starlark modules,
//! through a remote `load()`, and files or trees of files, through `fetch()`.
//! This crate holds the parts of that feature that need no network: it opens no
//! socket and starts no thread.
//!
//! * [`Source`] parses a source URL by the grammar of "Sources and URLs" in
//!   `architecture.md`, with its scheme, its kind (file or tree), whether it is
//!   immutable, its canonical URL, which is its identity in the cache, and a display form
//!   that holds no credential. It also resolves a relative module path against a remote
//!   module and names the file that a `fetch()` into a directory writes.
//! * [`is_remote`] tells a remote `load` target from a local path.
//! * [`parse_fragment`] reads the options of a remote `load()` URL's fragment, `ttl` and
//!   `on_failure`, expanding `${VAR}` and `${VAR:-default}` against the caller
//!   environment.
//! * [`validate_entry_path`] checks the relative path of a tree entry before anything is
//!   written.
//! * [`Fetcher`] is the fetcher contract: [`Fetcher::resolve`], the cheap check against
//!   the previous [`Validator`], and the content operations, [`Fetcher::get`] for a file,
//!   which also reports its executable bit as a [`FileInfo`], and [`Fetcher::list`],
//!   [`Fetcher::get_entry`] and [`Fetcher::get_batch`] for a tree, each with a
//!   [`Request`] that carries the cancellation signal and the request's headers. A
//!   fetcher is stateless and decides no policy.
//! * [`FetchError`] is a fetcher's error, whose [`ErrorClass`] tells "no answer" from a
//!   "definite" answer, a cancellation, a usage error and a local failure.
//! * [`Registry`] is the scheme registry, which the binary builds from the fetchers it is
//!   compiled with.
//! * [`fake`] holds an in-memory fake fetcher for the tests of kizz's crates.

mod entry;
mod error;
pub mod fake;
mod fetcher;
mod fragment;
mod percent;
mod registry;
mod source;
mod validator;

pub use entry::{EntryPathError, EntryPathProblem, validate_entry_path};
pub use error::{ErrorClass, FetchError, FetchProblem};
pub use fetcher::{BatchSink, Entry, EntryKind, Fetcher, FileInfo, Request, sink_error};
pub use fragment::{
    FragmentError, LoadOptions, OnFailure, Origin, Setting, parse_fragment, split_fragment,
};
pub use kizz_trace::Cancellation;
pub use registry::{Registry, UnknownScheme};
pub use source::{
    Location, Scheme, Source, SourceError, SourceKind, SourceProblem, is_full_commit_id, is_remote,
};
pub use validator::{Resolution, Resolved, Revision, Validator, ValidatorKind};
