// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The scheme registry: which fetcher serves each scheme.
//!
//! The binary builds the registry from (scheme, fetcher) pairs that are fixed
//! when kizz is compiled, and gives it to the engine; tests build one with the
//! fake fetcher. A source is looked up by its scheme, so the alias `git` finds
//! the fetcher of `git+https`, the scheme that its canonical form names.

use std::{collections::BTreeMap, fmt, sync::Arc};

use crate::{Fetcher, Scheme, Source};

/// The fetcher of each registered scheme.
#[derive(Clone, Default)]
pub struct Registry {
    /// The fetchers, by scheme.
    fetchers: BTreeMap<Scheme, Arc<dyn Fetcher>>,
}

impl Registry {
    /// A registry with no scheme.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A registry of `pairs`; a scheme given twice is served by its last fetcher.
    pub fn from_pairs(pairs: impl IntoIterator<Item = (Scheme, Arc<dyn Fetcher>)>) -> Self {
        let mut registry = Self::new();
        for (scheme, fetcher) in pairs {
            registry.register(scheme, fetcher);
        }
        registry
    }

    /// Register `fetcher` for `scheme`, and return the fetcher that served it
    /// before, if any.
    pub fn register(
        &mut self,
        scheme: Scheme,
        fetcher: Arc<dyn Fetcher>,
    ) -> Option<Arc<dyn Fetcher>> {
        self.fetchers.insert(scheme, fetcher)
    }

    /// The registered schemes, sorted by name.
    #[must_use]
    pub fn schemes(&self) -> Vec<Scheme> {
        let mut schemes: Vec<Scheme> = self.fetchers.keys().copied().collect();
        schemes.sort_by_key(|scheme| scheme.name());
        schemes
    }

    /// The fetcher of `source`'s scheme.
    ///
    /// # Errors
    ///
    /// [`UnknownScheme`] when no fetcher serves the scheme; its text lists every
    /// registered scheme.
    pub fn fetcher(
        &self,
        source: &Source,
    ) -> Result<&dyn Fetcher, UnknownScheme> {
        self.fetcher_of(source.scheme())
    }

    /// The fetcher of `scheme`.
    ///
    /// # Errors
    ///
    /// [`UnknownScheme`] when no fetcher serves the scheme; its text lists every
    /// registered scheme.
    pub fn fetcher_of(
        &self,
        scheme: Scheme,
    ) -> Result<&dyn Fetcher, UnknownScheme> {
        self.fetchers.get(&scheme).map(Arc::as_ref).ok_or_else(|| {
            UnknownScheme {
                scheme,
                registered: self.schemes(),
            }
        })
    }
}

impl fmt::Debug for Registry {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.debug_struct("Registry")
            .field("schemes", &self.schemes())
            .finish()
    }
}

/// A source whose scheme no registered fetcher serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownScheme {
    /// The scheme.
    pub scheme: Scheme,
    /// The registered schemes, sorted by name.
    pub registered: Vec<Scheme>,
}

impl fmt::Display for UnknownScheme {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        write!(f, "this kizz cannot fetch `{}` URLs; ", self.scheme)?;
        if self.registered.is_empty() {
            return f.write_str("it supports no scheme");
        }
        f.write_str("the supported schemes are ")?;
        for (index, scheme) in self.registered.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            write!(f, "`{scheme}`")?;
        }
        Ok(())
    }
}

impl std::error::Error for UnknownScheme {}
