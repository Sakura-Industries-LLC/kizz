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

mod entry;
mod fragment;
mod percent;
mod source;

pub use entry::{EntryPathError, EntryPathProblem, validate_entry_path};
pub use fragment::{
    FragmentError, LoadOptions, OnFailure, Origin, Setting, parse_fragment, split_fragment,
};
pub use source::{
    Location, Scheme, Source, SourceError, SourceKind, SourceProblem, is_full_commit_id, is_remote,
};
