// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Pure, offline fetch interfaces and URL parsing for remote `load()` and `fetch()`.
//!
//! This crate contains the network-free parts of kizz's asset-fetching
//! subsystem: it does not open sockets or spawn threads.
//!
//! * [`Source`] — parses source URLs (`https`, `http`, `github`, `git+`, `s3`), exposes
//!   canonical cache keys and credential-free display forms, resolves relative module
//!   paths, and computes destination filenames.
//! * [`is_remote`] — distinguishes remote `load()` targets from local paths.
//! * [`parse_fragment`] — parses `ttl` and `on_failure` options from remote `load()` URL
//!   fragments, expanding `${VAR}` and `${VAR:-default}` against the caller environment.
//! * [`validate_entry_path`] — validates relative paths within mirrored trees before
//!   writing to disk.
//! * [`Fetcher`] — stateless transport trait providing [`Fetcher::resolve`] for cheap
//!   freshness checks, [`Fetcher::get`] for single files, and [`Fetcher::list`],
//!   [`Fetcher::get_entry`], and [`Fetcher::get_batch`] for directory trees.
//! * [`FetchError`] — categorized fetch error whose [`ErrorClass`] separates transient
//!   transport failures from definite errors, cancellations, usage errors, and local
//!   failures.
//! * [`Registry`] — scheme-to-fetcher dispatch table constructed by the `kizz` binary.
//! * [`fake`] — in-memory fake fetcher for workspace tests.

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
