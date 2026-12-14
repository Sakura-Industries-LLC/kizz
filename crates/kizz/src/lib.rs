// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The `kizz` command-line tool.
//!
//! The `kizz` binary is a thin wrapper over this library's [`cli`] entry point,
//! which parses the command line and prints through the terminal helpers of the
//! `ui` module. The binary is the only crate that wires the engine of `kizz_core`
//! to the Linux tracer of `kizz_trace_linux`. The [`environment`] module lists the
//! environment variables that kizz reads.

mod build;
mod cache;
pub mod cli;
mod complete;
pub mod environment;
mod execute;
mod fetchers;
mod help;
mod list;
mod markdown;
#[allow(dead_code, reason = "the engine does not ask for the resolvers yet")]
mod resolvers;
mod run;
mod signals;
mod ui;
mod why;
