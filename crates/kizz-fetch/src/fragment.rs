// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The fragment options of a remote `load()` URL.
//!
//! The fragment, after `#`, is a list of `name=value` pairs separated by `&`. Its
//! options are `ttl`, an integer of 0 or more seconds with the built-in default
//! 0, and `on_failure`, `fail`, `warn` or `reuse` with the built-in default
//! `fail`. The fragment is split into options before expansion, so an expanded
//! value never adds an option.
//!
//! A value may use `${VAR}` and `${VAR:-default}`, with the shell's meaning of
//! `:-`: the default replaces a variable that is unset or empty. Only the braced
//! form is expanded, and a `$` that `{` does not follow is literal text. A `${`
//! without a closing `}`, with a name that is not letters, digits and `_` starting
//! with a letter or `_`, or with any operator other than `:-` makes the fragment
//! malformed, and so does a default that holds another `${`. A variable that is
//! unset or empty, without a default, gives its option the built-in default,
//! exactly as if the option were not given, and the option is marked as having
//! fallen back so that the caller can warn about it.

use std::{collections::BTreeMap, fmt};

/// What a remote module's check does when upstream gives no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub enum OnFailure {
    /// Fail the task, the built-in default.
    #[default]
    Fail,
    /// Use the stored copy with a loud warning.
    Warn,
    /// Use the stored copy with nothing on the terminal.
    Reuse,
}

impl OnFailure {
    /// The option value that names this policy: `fail`, `warn` or `reuse`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Fail => "fail",
            Self::Warn => "warn",
            Self::Reuse => "reuse",
        }
    }

    /// The policy that `name` names, or `None` when it names none.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "fail" => Some(Self::Fail),
            "warn" => Some(Self::Warn),
            "reuse" => Some(Self::Reuse),
            _ => None,
        }
    }
}

impl fmt::Display for OnFailure {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Where the value of a fragment option came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// The fragment does not give the option: the value is the built-in default.
    BuiltIn,
    /// The fragment gives the option, literally or through expansion.
    Fragment,
    /// The fragment gives the option, but a variable that it uses without a
    /// `:-default` is unset or empty, so the value is the built-in default. Kizz
    /// warns about it, because it may be a mistake.
    FellBack {
        /// The variable that is unset or empty.
        variable: String,
    },
}

/// The value of one fragment option and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setting<T> {
    /// The value in effect.
    pub value: T,
    /// Where it came from.
    pub origin: Origin,
}

impl<T> Setting<T> {
    /// A setting that holds the built-in default `value`.
    const fn built_in(value: T) -> Self {
        Self {
            value,
            origin: Origin::BuiltIn,
        }
    }

    /// The variable whose being unset or empty made this option fall back to its
    /// built-in default, if one did.
    #[must_use]
    pub fn fell_back(&self) -> Option<&str> {
        match &self.origin {
            Origin::FellBack { variable } => Some(variable),
            Origin::BuiltIn | Origin::Fragment => None,
        }
    }
}

/// The options of a remote `load()` URL's fragment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadOptions {
    /// `ttl`: seconds during which a successful check holds, by default 0.
    pub ttl: Setting<u64>,
    /// `on_failure`: what a check does when upstream gives no answer, by default
    /// `fail`.
    pub on_failure: Setting<OnFailure>,
}

impl Default for LoadOptions {
    fn default() -> Self {
        Self {
            ttl: Setting::built_in(0),
            on_failure: Setting::built_in(OnFailure::Fail),
        }
    }
}

impl LoadOptions {
    /// Each option that fell back to its built-in default, with the variable that
    /// was unset or empty, in the order `ttl`, `on_failure`.
    #[must_use]
    pub fn fallbacks(&self) -> Vec<(&'static str, &str)> {
        [
            ("ttl", self.ttl.fell_back()),
            ("on_failure", self.on_failure.fell_back()),
        ]
        .into_iter()
        .filter_map(|(option, variable)| variable.map(|variable| (option, variable)))
        .collect()
    }
}

/// A fragment that kizz cannot read: what is wrong and what is expected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FragmentError {
    /// A `#` with nothing after it.
    #[error(
        "the URL fragment after `#` is empty: expected `name=value` options separated by `&`, \
         the options being `ttl` and `on_failure`"
    )]
    Empty,
    /// Nothing between two `&`s, or before the first or after the last.
    #[error(
        "the URL fragment `{fragment}` has an empty option: expected `name=value` options \
         separated by single `&`s"
    )]
    EmptyOption {
        /// The whole fragment.
        fragment: String,
    },
    /// A pair without `=`.
    #[error("the URL fragment option `{pair}` has no `=`: expected `name=value`")]
    MissingEquals {
        /// The pair as written.
        pair: String,
    },
    /// An option that is not `ttl` or `on_failure`.
    #[error(
        "the URL fragment has the unknown option `{name}`: the options are `ttl` and `on_failure`"
    )]
    UnknownOption {
        /// The option's name as written.
        name: String,
    },
    /// An option given twice.
    #[error("the URL fragment gives the option `{name}` more than once: give each option once")]
    Repeated {
        /// The option's name.
        name: String,
    },
    /// A value whose `${` expansion is malformed.
    #[error(
        "the URL fragment option `{option}` has the malformed value `{value}`: {problem}; \
         expected `${{VAR}}` or `${{VAR:-default}}`, where VAR is letters, digits and `_` \
         starting with a letter or `_`"
    )]
    MalformedExpansion {
        /// The option's name.
        option: &'static str,
        /// The value as written.
        value: String,
        /// What is wrong with it.
        problem: &'static str,
    },
    /// A value that the option does not accept.
    #[error(
        "the URL fragment option `{option}` has the value `{value}`, from {origin}; \
         `{option}` accepts {accepted}"
    )]
    BadValue {
        /// The option's name.
        option: &'static str,
        /// The value after expansion.
        value: String,
        /// Where the value came from: the literal text, or the variables and
        /// defaults it was expanded from.
        origin: String,
        /// What the option accepts.
        accepted: &'static str,
    },
}

/// Split `url` at its first `#` into the URL and its fragment, if it has one.
///
/// `https://h/a#` gives the empty fragment, which [`parse_fragment`] rejects.
#[must_use]
pub fn split_fragment(url: &str) -> (&str, Option<&str>) {
    match url.split_once('#') {
        Some((url, fragment)) => (url, Some(fragment)),
        None => (url, None),
    }
}

/// Read the options of a remote `load()` URL's fragment.
///
/// `fragment` is the text after `#`, or `None` when the URL has no `#`, which
/// gives every option its built-in default. `caller` is the caller environment,
/// the only place that `${VAR}` takes values from.
///
/// # Errors
///
/// Returns [`FragmentError`] for an empty fragment, an empty option, a pair
/// without `=`, an unknown or repeated option, a malformed expansion, or a value
/// that its option does not accept.
pub fn parse_fragment(
    fragment: Option<&str>,
    caller: &BTreeMap<String, String>,
) -> Result<LoadOptions, FragmentError> {
    let mut options = LoadOptions::default();
    let Some(fragment) = fragment else {
        return Ok(options);
    };
    if fragment.is_empty() {
        return Err(FragmentError::Empty);
    }
    let mut seen_ttl = false;
    let mut seen_on_failure = false;
    for pair in fragment.split('&') {
        if pair.is_empty() {
            return Err(FragmentError::EmptyOption {
                fragment: fragment.to_owned(),
            });
        }
        let Some((name, raw)) = pair.split_once('=') else {
            return Err(FragmentError::MissingEquals {
                pair: pair.to_owned(),
            });
        };
        let seen = match name {
            "ttl" => &mut seen_ttl,
            "on_failure" => &mut seen_on_failure,
            _ => {
                return Err(FragmentError::UnknownOption {
                    name: name.to_owned(),
                });
            },
        };
        if *seen {
            return Err(FragmentError::Repeated {
                name: name.to_owned(),
            });
        }
        *seen = true;
        if name == "ttl" {
            options.ttl = setting(OptionName::Ttl, raw, caller, &parse_ttl, 0)?;
        } else {
            options.on_failure = setting(
                OptionName::OnFailure,
                raw,
                caller,
                &OnFailure::from_name,
                OnFailure::Fail,
            )?;
        }
    }
    Ok(options)
}

/// A fragment option, for messages.
#[derive(Debug, Clone, Copy)]
enum OptionName {
    /// `ttl`.
    Ttl,
    /// `on_failure`.
    OnFailure,
}

impl OptionName {
    /// The option's name.
    const fn name(self) -> &'static str {
        match self {
            Self::Ttl => "ttl",
            Self::OnFailure => "on_failure",
        }
    }

    /// What the option accepts.
    const fn accepted(self) -> &'static str {
        match self {
            Self::Ttl => "an integer of 0 or more seconds",
            Self::OnFailure => "`fail`, `warn` or `reuse`",
        }
    }
}

/// Expand the raw value of `option` and read it with `read`, or fall back to
/// `default` when a variable without a default is unset or empty.
fn setting<T>(
    option: OptionName,
    raw: &str,
    caller: &BTreeMap<String, String>,
    read: &dyn Fn(&str) -> Option<T>,
    default: T,
) -> Result<Setting<T>, FragmentError> {
    let expansion = expand(raw, caller).map_err(|problem| {
        FragmentError::MalformedExpansion {
            option: option.name(),
            value: raw.to_owned(),
            problem,
        }
    })?;
    if let Some(variable) = expansion.unset {
        return Ok(Setting {
            value: default,
            origin: Origin::FellBack { variable },
        });
    }
    match read(&expansion.value) {
        Some(value) => {
            Ok(Setting {
                value,
                origin: Origin::Fragment,
            })
        },
        None => {
            Err(FragmentError::BadValue {
                option: option.name(),
                accepted: option.accepted(),
                origin: if expansion.sources.is_empty() {
                    format!("the literal text `{}={raw}`", option.name())
                } else {
                    expansion.sources.join(" and ")
                },
                value: expansion.value,
            })
        },
    }
}

/// A `ttl` value: decimal digits only, so no sign, and within `u64`.
fn parse_ttl(value: &str) -> Option<u64> {
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        value.parse().ok()
    } else {
        None
    }
}

/// The result of expanding one option value.
struct Expansion {
    /// The expanded value.
    value: String,
    /// The first variable used without a default that is unset or empty.
    unset: Option<String>,
    /// Where each expanded part came from, for messages.
    sources: Vec<String>,
}

/// Expand the `${VAR}` and `${VAR:-default}` of `raw` against `caller`.
fn expand(
    raw: &str,
    caller: &BTreeMap<String, String>,
) -> Result<Expansion, &'static str> {
    let mut expansion = Expansion {
        value: String::with_capacity(raw.len()),
        unset: None,
        sources: Vec::new(),
    };
    let mut rest = raw;
    while let Some((before, after)) = rest.split_once('$') {
        expansion.value.push_str(before);
        let Some(braced) = after.strip_prefix('{') else {
            expansion.value.push('$');
            rest = after;
            continue;
        };
        let Some((inner, tail)) = braced.split_once('}') else {
            return Err("a `${` has no closing `}`");
        };
        let (name, default) = match inner.split_once(":-") {
            Some((name, default)) => (name, Some(default)),
            None => (inner, None),
        };
        if !is_variable_name(name) {
            return Err("a `${...}` holds no valid variable name, or an operator other than `:-`");
        }
        if default.is_some_and(|default| default.contains("${")) {
            return Err("a default holds another `${`");
        }
        let value = caller.get(name).filter(|value| !value.is_empty());
        match (value, default) {
            (Some(value), _) => {
                expansion.value.push_str(value);
                expansion.sources.push(format!("the variable `{name}`"));
            },
            (None, Some(default)) => {
                expansion.value.push_str(default);
                expansion.sources.push(format!(
                    "the default of `${{{inner}}}`, because `{name}` is unset or empty"
                ));
            },
            (None, None) => {
                if expansion.unset.is_none() {
                    expansion.unset = Some(name.to_owned());
                }
            },
        }
        rest = tail;
    }
    expansion.value.push_str(rest);
    Ok(expansion)
}

/// Whether `name` is a variable name: a letter or `_`, then letters, digits and
/// `_`.
fn is_variable_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Unit tests for the fragment options.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        FragmentError, LoadOptions, OnFailure, Origin, Setting, parse_fragment, split_fragment,
    };

    /// The caller environment of `pairs`.
    fn caller(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|&(name, value)| (name.to_owned(), value.to_owned()))
            .collect()
    }

    /// Parse `fragment` against `pairs`.
    fn parse(
        fragment: &str,
        pairs: &[(&str, &str)],
    ) -> Result<LoadOptions, FragmentError> {
        parse_fragment(Some(fragment), &caller(pairs))
    }

    /// A setting given by the fragment.
    fn given<T>(value: T) -> Setting<T> {
        Setting {
            value,
            origin: Origin::Fragment,
        }
    }

    /// A setting that fell back because `variable` is unset or empty.
    fn fell_back<T>(
        value: T,
        variable: &str,
    ) -> Setting<T> {
        Setting {
            value,
            origin: Origin::FellBack {
                variable: variable.to_owned(),
            },
        }
    }

    /// The URL is split at its first `#`, and a `#` with nothing after it gives
    /// the empty fragment.
    #[test]
    fn splits_at_the_first_hash() {
        assert_eq!(split_fragment("https://h/a"), ("https://h/a", None));
        assert_eq!(
            split_fragment("https://h/a#ttl=1#x"),
            ("https://h/a", Some("ttl=1#x"))
        );
        assert_eq!(split_fragment("https://h/a#"), ("https://h/a", Some("")));
    }

    /// No fragment gives the built-in defaults: 0 and `fail`.
    #[test]
    fn no_fragment_gives_built_in_defaults() {
        let options = parse_fragment(None, &caller(&[])).unwrap();
        assert_eq!(options, LoadOptions::default());
        assert_eq!(options.ttl.value, 0);
        assert_eq!(options.ttl.origin, Origin::BuiltIn);
        assert_eq!(options.on_failure.value, OnFailure::Fail);
        assert_eq!(options.fallbacks(), Vec::<(&str, &str)>::new());
    }

    /// `ttl=5&on_failure=warn` parses, and so does each option alone.
    #[test]
    fn literal_options_parse() {
        let options = parse("ttl=5&on_failure=warn", &[]).unwrap();
        assert_eq!(options.ttl, given(5));
        assert_eq!(options.on_failure, given(OnFailure::Warn));
        let options = parse("on_failure=reuse", &[]).unwrap();
        assert_eq!(options.ttl, Setting {
            value: 0,
            origin: Origin::BuiltIn
        });
        assert_eq!(options.on_failure, given(OnFailure::Reuse));
        assert_eq!(parse("ttl=0", &[]).unwrap().ttl, given(0));
        assert_eq!(
            parse("on_failure=fail", &[]).unwrap().on_failure,
            given(OnFailure::Fail)
        );
    }

    /// Each malformed fragment fails with a message that says what is expected.
    #[test]
    fn malformed_fragments_fail() {
        let empty = parse("", &[]).unwrap_err();
        assert_eq!(empty, FragmentError::Empty);
        assert!(
            empty.to_string().contains("expected `name=value` options"),
            "{empty}"
        );

        let unknown = parse("ttl=1&retries=3", &[]).unwrap_err();
        assert!(matches!(&unknown, FragmentError::UnknownOption { name } if name == "retries"));
        assert!(
            unknown
                .to_string()
                .contains("the options are `ttl` and `on_failure`"),
            "{unknown}"
        );

        let repeated = parse("ttl=1&ttl=2", &[]).unwrap_err();
        assert!(matches!(&repeated, FragmentError::Repeated { name } if name == "ttl"));
        assert!(
            repeated.to_string().contains("give each option once"),
            "{repeated}"
        );

        let no_equals = parse("ttl", &[]).unwrap_err();
        assert!(matches!(&no_equals, FragmentError::MissingEquals { pair } if pair == "ttl"));
        assert!(
            no_equals.to_string().contains("expected `name=value`"),
            "{no_equals}"
        );

        for fragment in ["ttl=1&", "&ttl=1", "ttl=1&&on_failure=warn"] {
            let error = parse(fragment, &[]).unwrap_err();
            assert!(
                matches!(error, FragmentError::EmptyOption { .. }),
                "{fragment}: {error}"
            );
            assert!(
                error.to_string().contains("separated by single `&`s"),
                "{error}"
            );
        }
    }

    /// A bad literal value names the option, the value, the literal text it came
    /// from and what is accepted.
    #[test]
    fn bad_literal_values_fail() {
        for value in ["-1", "abc", "", "+5", "1.5", "99999999999999999999"] {
            let error = parse(&format!("ttl={value}"), &[]).unwrap_err().to_string();
            assert!(error.contains("option `ttl`"), "{error}");
            assert!(error.contains(&format!("the value `{value}`")), "{error}");
            assert!(
                error.contains(&format!("the literal text `ttl={value}`")),
                "{error}"
            );
            assert!(error.contains("an integer of 0 or more seconds"), "{error}");
        }
        let error = parse("on_failure=ignore", &[]).unwrap_err().to_string();
        assert!(error.contains("option `on_failure`"), "{error}");
        assert!(error.contains("the value `ignore`"), "{error}");
        assert!(
            error.contains("the literal text `on_failure=ignore`"),
            "{error}"
        );
        assert!(error.contains("`fail`, `warn` or `reuse`"), "{error}");
    }

    /// A bad expanded value names the variable it came from, or the default that
    /// gave it.
    #[test]
    fn bad_expanded_values_name_their_origin() {
        let error = parse("ttl=${LIB_TTL}", &[("LIB_TTL", "soon")])
            .unwrap_err()
            .to_string();
        assert!(error.contains("the value `soon`"), "{error}");
        assert!(error.contains("from the variable `LIB_TTL`"), "{error}");
        assert!(error.contains("an integer of 0 or more seconds"), "{error}");

        let error = parse("on_failure=${MODE:-never}", &[])
            .unwrap_err()
            .to_string();
        assert!(error.contains("the value `never`"), "{error}");
        assert!(
            error.contains("the default of `${MODE:-never}`, because `MODE` is unset or empty"),
            "{error}"
        );
        assert!(error.contains("`fail`, `warn` or `reuse`"), "{error}");
    }

    /// `${VAR}` takes a set variable's value, with literal text around it.
    #[test]
    fn expands_a_set_variable() {
        let options = parse("ttl=${LIB_TTL}&on_failure=${MODE}", &[
            ("LIB_TTL", "30"),
            ("MODE", "reuse"),
        ])
        .unwrap();
        assert_eq!(options.ttl, given(30));
        assert_eq!(options.on_failure, given(OnFailure::Reuse));
        assert_eq!(
            parse("ttl=1${ZEROS}", &[("ZEROS", "00")]).unwrap().ttl,
            given(100)
        );
    }

    /// `${VAR:-d}` takes a set variable's value, and the default when the
    /// variable is unset or empty, as the shell's `:-` does.
    #[test]
    fn expands_with_a_default() {
        let set = &[("LIB_TTL", "7")];
        assert_eq!(parse("ttl=${LIB_TTL:-60}", set).unwrap().ttl, given(7));
        assert_eq!(parse("ttl=${LIB_TTL:-60}", &[]).unwrap().ttl, given(60));
        let empty = &[("LIB_TTL", "")];
        assert_eq!(parse("ttl=${LIB_TTL:-60}", empty).unwrap().ttl, given(60));
        let options = parse("on_failure=${MODE:-warn}", &[]).unwrap();
        assert_eq!(options.on_failure, given(OnFailure::Warn));
        assert_eq!(options.fallbacks(), Vec::<(&str, &str)>::new());
    }

    /// `${VAR}` unset or empty gives the built-in default, marked as fallen back
    /// with the variable's name.
    #[test]
    fn unset_or_empty_variable_falls_back() {
        let options = parse("ttl=${LIB_TTL}&on_failure=${MODE}", &[("MODE", "")]).unwrap();
        assert_eq!(options.ttl, fell_back(0, "LIB_TTL"));
        assert_eq!(options.on_failure, fell_back(OnFailure::Fail, "MODE"));
        assert_eq!(options.fallbacks(), vec![
            ("ttl", "LIB_TTL"),
            ("on_failure", "MODE")
        ]);
        assert_eq!(options.ttl.fell_back(), Some("LIB_TTL"));
        let options = parse("ttl=1${MISSING}", &[]).unwrap();
        assert_eq!(options.ttl, fell_back(0, "MISSING"));
    }

    /// A `$` that `{` does not follow is literal text, so `$VAR` is not expanded
    /// and makes `ttl` a bad value.
    #[test]
    fn unbraced_dollar_is_literal() {
        let error = parse("ttl=$LIB_TTL", &[("LIB_TTL", "5")]).unwrap_err();
        assert!(
            matches!(&error, FragmentError::BadValue { value, .. } if value == "$LIB_TTL"),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains("the literal text `ttl=$LIB_TTL`"),
            "{error}"
        );
        let error = parse("on_failure=warn$", &[]).unwrap_err();
        assert!(matches!(&error, FragmentError::BadValue { value, .. } if value == "warn$"));
    }

    /// An unterminated `${`, a bad name, another operator and a nested `${` in a
    /// default make the fragment malformed.
    #[test]
    fn malformed_expansions_fail() {
        for (value, problem) in [
            ("${LIB_TTL", "no closing `}`"),
            ("${LIB_TTL:-5", "no closing `}`"),
            ("${}", "no valid variable name"),
            ("${1X}", "no valid variable name"),
            ("${LIB-TTL}", "no valid variable name"),
            ("${LIB_TTL-5}", "an operator other than `:-`"),
            ("${LIB_TTL:=5}", "an operator other than `:-`"),
            ("${LIB_TTL:-${OTHER}}", "a default holds another `${`"),
        ] {
            let error = parse(&format!("ttl={value}"), &[("LIB_TTL", "5")]).unwrap_err();
            assert!(
                matches!(&error, FragmentError::MalformedExpansion { option: "ttl", value: v, .. } if v == value),
                "{value}: {error}"
            );
            let message = error.to_string();
            assert!(message.contains(problem), "{message}");
            assert!(
                message.contains("expected `${VAR}` or `${VAR:-default}`"),
                "{message}"
            );
        }
    }

    /// An expanded value never adds an option, because the fragment is split
    /// before expansion.
    #[test]
    fn expansion_never_adds_an_option() {
        let error = parse("on_failure=${MODE}", &[("MODE", "warn&ttl=5")]).unwrap_err();
        assert!(
            matches!(&error, FragmentError::BadValue { value, .. } if value == "warn&ttl=5"),
            "{error}"
        );
    }
}
