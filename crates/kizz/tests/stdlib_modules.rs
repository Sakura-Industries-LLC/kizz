// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of the repository's `stdlib/language/rust.star`,
//! `stdlib/language/python.star`, `stdlib/language/typst.star`, the release
//! helpers of `stdlib/service/github.star`, the socket patterns of
//! `stdlib/os/linux.star`, and the modules of `stdlib/tool/`: the built `kizz`
//! loads each by its absolute path in a temporary project.
//!
//! Every run of `kizz` gets a cache and a home in temporary directories and an
//! explicit environment. No test reaches the network: every run names a
//! resolver configuration that points at an unused local port
//! (`KIZZ_TEST_RESOLV_CONF`), and no task has host-name rules. Cargo reads
//! only a temporary workspace with no dependencies, with a temporary
//! `CARGO_HOME`, and the release helpers push to a bare repository in a
//! temporary directory, by path. Git, in the tests and in the tasks, reads no
//! system or global configuration. Stand-in programs in a temporary directory
//! print the commands that the Cargo, uv, Python, Typst, container and kizz
//! helpers build, and a `git` wrapper
//! stands in for an SSH remote's use of an agent. The socket tests connect
//! only to Unix sockets in the project's temporary directory.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and read the test's own environment"
)]

use std::{
    error::Error,
    fmt::Write as _,
    fs, io,
    os::unix::{fs::PermissionsExt as _, net::UnixListener},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use tempfile::TempDir;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The global options of every run: no color and no banner.
const PLAIN: [&str; 3] = ["--color", "never", "--no-banner"];

/// The marker before the JSON value that a task prints.
const MARK: &str = "VALUE ";

/// The port of the test resolver configuration, where no resolver listens.
const UNUSED_PORT: u16 = 1;

/// The version that the release tests tag.
const VERSION: &str = "1.2.3";

/// The tag of [`VERSION`].
const TAG: &str = "refs/tags/v1.2.3";

/// A stand-in program that prints its arguments on one line after `ARGS`.
const ECHO: &str = "#!/bin/sh\nprintf 'ARGS'\nprintf ' %s' \"$@\"\necho\n";

/// What one run of `kizz` produced.
#[derive(Debug)]
struct Run {
    /// The exit code, or `None` when a signal killed the process.
    status: Option<i32>,
    /// Standard output, with invalid UTF-8 replaced.
    stdout: String,
    /// Standard error, with invalid UTF-8 replaced.
    stderr: String,
}

impl Run {
    /// The JSON value that the task printed after [`MARK`], the same in every pass.
    fn value(&self) -> TestResult<serde_json::Value> {
        let mut printed = Vec::new();
        for line in self.stdout.lines() {
            if let Some((_, json)) = line.split_once(MARK) {
                printed.push(serde_json::from_str::<serde_json::Value>(json)?);
            }
        }
        let first = printed.first().cloned().ok_or("no value printed")?;
        assert!(printed.iter().all(|value| *value == first), "{self:?}");
        Ok(first)
    }

    /// Whether the output or the error output contains `text`.
    fn says(
        &self,
        text: &str,
    ) -> bool {
        self.stdout.contains(text) || self.stderr.contains(text)
    }
}

/// A project, a cache, a home and a directory of stand-in programs, each in a
/// temporary directory.
struct Project {
    /// The project directory.
    _dir: TempDir,
    /// The project directory, with every symbolic link resolved.
    root: PathBuf,
    /// The cache directory.
    cache: TempDir,
    /// The home directory of `kizz` and of its tasks, also `CARGO_HOME`'s parent.
    home: TempDir,
    /// The directory of stand-in programs, first on `PATH`.
    bin: TempDir,
}

impl Project {
    /// An empty project and cache, a home that holds the `resolv.conf` of
    /// `KIZZ_TEST_RESOLV_CONF`, and an empty directory of stand-in programs.
    fn new() -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let home = tempfile::tempdir()?;
        fs::write(home.path().join("resolv.conf"), "nameserver 127.0.0.1\n")?;
        Ok(Self {
            _dir: dir,
            root,
            cache: tempfile::tempdir()?,
            home,
            bin: tempfile::tempdir()?,
        })
    }

    /// Write `content` to the file `relative` of the project, creating its directory.
    fn write(
        &self,
        relative: &str,
        content: &str,
    ) -> TestResult {
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
        Ok(())
    }

    /// Write the stand-in program `name`, which prints its arguments.
    fn stand_in(
        &self,
        name: &str,
    ) -> TestResult<PathBuf> {
        let path = self.bin.path().join(name);
        fs::write(&path, ECHO)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        Ok(path)
    }

    /// Write the `kizz.md` of the project with one task `check` of target `ci`,
    /// never cached, whose body follows the loads `loads` of the repository's
    /// stdlib scripts, given as `(script, [symbols])`, and an `env.inherit` of
    /// the variables of [`Project::environment`].
    fn kizz_md(
        &self,
        loads: &[(&str, &[&str])],
        body: &str,
    ) -> TestResult {
        let stdlib = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../stdlib")
            .canonicalize()?;
        let mut content = String::from("# Check\n\n```starlark check tags=[ci] cache=never\n");
        for (script, symbols) in loads {
            let module = stdlib.join(script);
            let module = module.to_str().ok_or("the module's path is not UTF-8")?;
            write!(content, "load(\"{module}\"")?;
            for symbol in *symbols {
                write!(content, ", \"{symbol}\"")?;
            }
            content.push_str(")\n");
        }
        writeln!(
            content,
            "env.inherit(\"PATH\", \"HOME\", \"CARGO_HOME\", \"RUSTUP_HOME\", \
             \"RUSTUP_TOOLCHAIN\", \"GIT_CONFIG_NOSYSTEM\", \"GIT_CONFIG_GLOBAL\")\n{body}\n```"
        )?;
        self.write("kizz.md", &content)
    }

    /// The `PATH` of every run: the stand-in programs, the directory of the
    /// Cargo that runs the tests, then the system's.
    fn path(&self) -> TestResult<String> {
        let mut path = self.bin.path().to_str().ok_or("not UTF-8")?.to_owned();
        if let Some(dir) = std::env::var_os("CARGO")
            .as_deref()
            .and_then(|cargo| Path::new(cargo).parent())
        {
            path.push(':');
            path.push_str(dir.to_str().ok_or("not UTF-8")?);
        }
        path.push_str(":/usr/bin:/bin");
        Ok(path)
    }

    /// The explicit environment of every run and of the Git commands of the
    /// tests: the cache, [`Project::path`], the temporary home, a `CARGO_HOME`
    /// in it, rustup's toolchain locations of the test's own environment, and a
    /// Git with no system or global configuration.
    fn environment(&self) -> TestResult<Vec<(String, String)>> {
        let home = self.home.path().to_str().ok_or("not UTF-8")?;
        let mut variables = vec![
            (
                "KIZZ_CACHE_DIR".to_owned(),
                self.cache.path().to_str().ok_or("not UTF-8")?.to_owned(),
            ),
            ("PATH".to_owned(), self.path()?),
            ("HOME".to_owned(), home.to_owned()),
            ("CARGO_HOME".to_owned(), format!("{home}/cargo")),
            ("GIT_CONFIG_NOSYSTEM".to_owned(), "1".to_owned()),
            ("GIT_CONFIG_GLOBAL".to_owned(), "/dev/null".to_owned()),
        ];
        let rustup_home = std::env::var("RUSTUP_HOME").ok().or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|home| format!("{home}/.rustup"))
        });
        if let Some(rustup_home) = rustup_home {
            variables.push(("RUSTUP_HOME".to_owned(), rustup_home));
        }
        if let Ok(toolchain) = std::env::var("RUSTUP_TOOLCHAIN") {
            variables.push(("RUSTUP_TOOLCHAIN".to_owned(), toolchain));
        }
        Ok(variables)
    }

    /// Run `kizz --verbose build ci` in the project, with the test resolver
    /// configuration, which names an unused local port.
    fn build(&self) -> TestResult<Run> {
        self.build_with(&[])
    }

    /// Run [`Project::build`] with the variables `extra` added to the explicit
    /// environment.
    fn build_with(
        &self,
        extra: &[(&str, &str)],
    ) -> TestResult<Run> {
        self.kizz(&["--verbose", "build", "ci"], extra)
    }

    /// Run `kizz` with `args` in the project, with the explicit environment,
    /// the variables `extra`, and the test resolver configuration.
    fn kizz(
        &self,
        args: &[&str],
        extra: &[(&str, &str)],
    ) -> TestResult<Run> {
        let resolv_conf = format!(
            "{UNUSED_PORT}:{}",
            self.home.path().join("resolv.conf").display()
        );
        let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
            .args(PLAIN)
            .args(args)
            .env_clear()
            .envs(self.environment()?)
            .envs(extra.iter().copied())
            .env("KIZZ_TEST_RESOLV_CONF", resolv_conf)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .output()?;
        Ok(Run {
            status: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    /// Run `git` with `args` in `dir`, with the explicit environment, and return
    /// its trimmed output; a failure fails the test.
    fn git(
        &self,
        dir: &Path,
        args: &[&str],
    ) -> TestResult<String> {
        let output = Command::new("git")
            .args(args)
            .env_clear()
            .envs(self.environment()?)
            .envs([
                ("GIT_AUTHOR_NAME", "Test"),
                ("GIT_AUTHOR_EMAIL", "test@example.invalid"),
                ("GIT_COMMITTER_NAME", "Test"),
                ("GIT_COMMITTER_EMAIL", "test@example.invalid"),
            ])
            .current_dir(dir)
            .stdin(Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err(
                format!("git {args:?}: {}", String::from_utf8_lossy(&output.stderr)).into(),
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    /// The object that `reference` names in `dir`, or `None`.
    fn oid(
        &self,
        dir: &Path,
        reference: &str,
    ) -> TestResult<Option<String>> {
        let output = self.git(dir, &["for-each-ref", "--format=%(objectname)", reference])?;
        Ok(if output.is_empty() {
            None
        } else {
            Some(output)
        })
    }
}

/// A Cargo workspace with the package `alpha` at version 0.4.2 and the lock
/// file that the Cargo running the tests generates offline.
fn workspace() -> TestResult<Project> {
    let project = Project::new()?;
    project.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"alpha\"]\nresolver = \"2\"\n",
    )?;
    project.write(
        "alpha/Cargo.toml",
        "[package]\nname = \"alpha\"\nversion = \"0.4.2\"\nedition = \"2021\"\n",
    )?;
    project.write("alpha/src/lib.rs", "")?;
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .args(["generate-lockfile", "--offline"])
        .env_clear()
        .envs(project.environment()?)
        .current_dir(&project.root)
        .stdin(Stdio::null())
        .output()?;
    assert!(output.status.success(), "{output:?}");
    Ok(project)
}

/// `crate_version` reads a workspace package's version through `cargo metadata
/// --no-deps`, with and without `--locked`.
#[test]
fn crate_version_reads_the_workspace_package() -> TestResult {
    let project = workspace()?;
    project.kizz_md(
        &[("language/rust.star", &["crate_version"])],
        &format!(
            "print(\"{MARK}\" + json.encode([crate_version(\"alpha\"), crate_version(\"alpha\", \
             locked = True)]))"
        ),
    )?;
    let run = project.build()?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        run.value()?,
        serde_json::json!(["0.4.2", "0.4.2"]),
        "{run:?}"
    );
    Ok(())
}

/// `crate_version` of a package that the workspace lacks fails the task and
/// names the package.
#[test]
fn crate_version_of_a_missing_package_fails_and_names_it() -> TestResult {
    let project = workspace()?;
    project.kizz_md(
        &[("language/rust.star", &["crate_version"])],
        "crate_version(\"omega\")",
    )?;
    let run = project.build()?;
    assert_ne!(run.status, Some(0), "{run:?}");
    assert!(run.says("did not include the package \"omega\""), "{run:?}");
    Ok(())
}

/// The Cargo helpers build the commands of kizz's own tasks, which a stand-in
/// `cargo` prints, and `cargo_ignores` and `CRATES_IO` hold the expected values.
#[test]
fn the_cargo_helpers_build_the_expected_commands() -> TestResult {
    let project = Project::new()?;
    let cargo = project.stand_in("cargo")?;
    let deny = project.stand_in("cargo-deny")?;
    let deny = deny.to_str().ok_or("not UTF-8")?;
    project.kizz_md(
        &[(
            "language/rust.star",
            &[
                "CRATES_IO",
                "cargo_build",
                "cargo_clippy",
                "cargo_deny",
                "cargo_doc",
                "cargo_fmt",
                "cargo_ignores",
                "cargo_test",
            ],
        )],
        &format!(
            "out = [\n\
             cargo_fmt(toolchain = \"nightly\"),\n\
             cargo_fmt(check = True, toolchain = \"nightly\"),\n\
             cargo_clippy(\"--workspace\", \"--all-targets\", lints = [\"-D\", \"warnings\"], \
             network = []),\n\
             cargo_test(\"--workspace\", \"--all-features\", untraced = True),\n\
             cargo_doc(\"--workspace\", \"--no-deps\", env = {{\"RUSTDOCFLAGS\": \"-D warnings\"}}),\n\
             cargo_build(\"--workspace\", \"--release\"),\n\
             cargo_deny(\"{deny}\", \"bans\", \"licenses\", \"sources\"),\n\
             cargo_deny(\"{deny}\", \"advisories\", always = True, expect = None),\n\
             ]\n\
             print(\"{MARK}\" + json.encode([r.stdout.strip() for r in out] + CRATES_IO + \
             cargo_ignores(target_dir = \"t\", cargo_home = \"/c\")[:1] + \
             cargo_ignores(target_dir = \"t\", cargo_home = \"/c\")[-1:]))"
        ),
    )?;
    let run = project.build()?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(cargo.exists());
    assert_eq!(
        run.value()?,
        serde_json::json!([
            "ARGS +nightly fmt --all",
            "ARGS +nightly fmt --all -- --check",
            "ARGS clippy --workspace --all-targets -- -D warnings",
            "ARGS test --workspace --all-features",
            "ARGS doc --workspace --no-deps",
            "ARGS build --workspace --release",
            "ARGS check bans licenses sources",
            "ARGS check advisories",
            "index.crates.io",
            "static.crates.io",
            "t/.rustc_info.json",
            "/c/.global-cache-wal",
        ]),
        "{run:?}"
    );
    Ok(())
}

/// A stand-in `cargo` for `cargo_rustdoc`: `metadata` prints a target directory
/// of `target` under the working directory, and any other command prints its
/// arguments and `RUSTDOCFLAGS` after `ARGS`.
const RUSTDOC_CARGO: &str = "#!/bin/sh\nif [ \"$1\" = metadata ]; then\n  printf \
                             '{\"target_directory\":\"%s/target\"}\\n' \"$(pwd -P)\"\n  exit \
                             0\nfi\nprintf 'ARGS'\nprintf ' %s' \"$@\"\nprintf ' \
                             RUSTDOCFLAGS=%s' \"$RUSTDOCFLAGS\"\necho\n";

/// A project whose `cargo` is [`RUSTDOC_CARGO`] and whose task runs `body`
/// after loading `cargo_rustdoc`.
fn rustdoc_project(body: &str) -> TestResult<Project> {
    let project = Project::new()?;
    let path = project.bin.path().join("cargo");
    fs::write(&path, RUSTDOC_CARGO)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    project.write("docs/static/.keep", "")?;
    project.kizz_md(&[("language/rust.star", &["cargo_rustdoc"])], body)?;
    Ok(project)
}

/// `cargo_rustdoc` without `static_dir` runs `cargo doc` with `RUSTDOCFLAGS`
/// over the caller's `env`, returns the doc directory, and makes no link.
#[test]
fn cargo_rustdoc_without_static_dir_makes_no_link() -> TestResult {
    let project = rustdoc_project(&format!(
        "doc_dir = cargo_rustdoc(\"--workspace\", \"--no-deps\", index_crate = \"alpha\")\n\
         plain = cargo_rustdoc(\"--no-deps\", rustdocflags = None, env = {{\"RUSTDOCFLAGS\": \
         \"--cfg x\"}}, stream = False)\n\
         print(\"{MARK}\" + json.encode([doc_dir, plain]))"
    ))?;
    let run = project.build()?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let doc_dir = format!("{}/target/doc", project.root.display());
    assert_eq!(
        run.value()?,
        serde_json::json!([doc_dir, doc_dir]),
        "{run:?}"
    );
    assert!(
        run.says("ARGS doc --workspace --no-deps RUSTDOCFLAGS=-D warnings"),
        "{run:?}"
    );
    let entries = fs::read_dir(project.root.join("docs/static"))?.count();
    assert_eq!(entries, 1, "only the placeholder: {run:?}");
    Ok(())
}

/// `cargo_rustdoc` with `static_dir` links it to the doc directory, and calling
/// it again, in the same build and in another, keeps the link.
#[test]
fn cargo_rustdoc_links_static_dir_idempotently() -> TestResult {
    let project = rustdoc_project(&format!(
        "first = cargo_rustdoc(\"--no-deps\", static_dir = \"docs/static/rustdoc\")\n\
         second = cargo_rustdoc(\"--no-deps\", static_dir = \"docs/static/rustdoc\")\n\
         print(\"{MARK}\" + json.encode([first, second]))"
    ))?;
    let doc_dir = format!("{}/target/doc", project.root.display());
    let link = project.root.join("docs/static/rustdoc");
    for _ in 0..2 {
        let run = project.build()?;
        assert_eq!(run.status, Some(0), "{run:?}");
        assert_eq!(
            run.value()?,
            serde_json::json!([doc_dir, doc_dir]),
            "{run:?}"
        );
        assert_eq!(fs::read_link(&link)?, PathBuf::from(&doc_dir), "{run:?}");
    }
    Ok(())
}

/// `pyproject_version` reads `[project].version`, and `uv_run` builds its `uv
/// run` command, which a stand-in `uv` prints.
#[test]
fn pyproject_version_and_uv_run() -> TestResult {
    let project = Project::new()?;
    project.stand_in("uv")?;
    project.write(
        "pyproject.toml",
        "[project]\nname = \"beta\"\nversion = \"2.5.0\"\n",
    )?;
    project.write("sub/pyproject.toml", "[project]\nname = \"gamma\"\n")?;
    project.kizz_md(
        &[("language/python.star", &[
            "PYTHON_IGNORES",
            "pyproject_version",
            "uv_run",
        ])],
        &format!(
            "print(\"{MARK}\" + json.encode([pyproject_version(), uv_run(\"script.py\", \"a\", \
             \"b\").stdout.strip(), len(PYTHON_IGNORES)]))"
        ),
    )?;
    let run = project.build()?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        run.value()?,
        serde_json::json!([
            "2.5.0",
            "ARGS run --no-project --no-python-downloads --no-cache script.py a b",
            2
        ]),
        "{run:?}"
    );

    project.kizz_md(
        &[("language/python.star", &["pyproject_version"])],
        "pyproject_version(\"sub/pyproject.toml\")",
    )?;
    let run = project.build()?;
    assert_ne!(run.status, Some(0), "{run:?}");
    assert!(
        run.says("\"sub/pyproject.toml\" has no string [project].version"),
        "{run:?}"
    );
    Ok(())
}

/// `python_run` runs a script on the named interpreter, which a stand-in
/// `python3` prints.
#[test]
fn python_run_builds_the_command() -> TestResult {
    let project = Project::new()?;
    project.stand_in("python3")?;
    project.kizz_md(
        &[("language/python.star", &["python_run"])],
        &format!(
            "print(\"{MARK}\" + json.encode([python_run(\"tool.py\", \"x\").stdout.strip()]))"
        ),
    )?;
    let run = project.build()?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        run.value()?,
        serde_json::json!(["ARGS tool.py x"]),
        "{run:?}"
    );
    Ok(())
}

/// `mise_pins` reports a mismatched pin and a tool that the reference lacks,
/// fixes only the version literals, and then fails only for the missing tool.
#[test]
fn mise_pins_checks_and_fixes_versions() -> TestResult {
    let project = Project::new()?;
    let config = "[tools]\nnode = \"1.0\"\n\"aqua:a/b\" = { version = \"2.0\", os = [\"linux\"] \
                  }\n";
    project.write("mise.toml", config)?;
    project.write(
        "ref.toml",
        "[tools]\nnode = \"1.1\"\n\"aqua:a/b\" = { version = \"2.1\", other = 1 }\n",
    )?;
    project.kizz_md(
        &[("tool/mise.star", &["mise_pins"])],
        &format!("print(\"{MARK}\" + json.encode([mise_pins(\"ref.toml\", expect = [0, 1]).rc]))"),
    )?;
    let run = project.build()?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.value()?, serde_json::json!([1]), "{run:?}");
    assert!(
        run.says("node: mise.toml pins 1.0; ref.toml pins 1.1"),
        "{run:?}"
    );
    assert_eq!(fs::read_to_string(project.root.join("mise.toml"))?, config);

    project.kizz_md(
        &[("tool/mise.star", &["mise_pins"])],
        "mise_pins(\"ref.toml\", fix = True)\nmise_pins(\"ref.toml\")",
    )?;
    let run = project.build()?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        fs::read_to_string(project.root.join("mise.toml"))?,
        "[tools]\nnode = \"1.1\"\n\"aqua:a/b\" = { version = \"2.1\", os = [\"linux\"] }\n"
    );

    project.write("mise.toml", "[tools]\nnode = \"1.1\"\nzig = \"0.1\"\n")?;
    project.kizz_md(
        &[("tool/mise.star", &["mise_pins"])],
        "mise_pins(\"ref.toml\", fix = True)",
    )?;
    let run = project.build()?;
    assert_ne!(run.status, Some(0), "{run:?}");
    assert!(
        run.says("zig: the reference ref.toml does not pin this tool"),
        "{run:?}"
    );
    Ok(())
}

/// `typst_compile`, `container_run`, `container_kizz` and `nested_kizz` build
/// their commands, which stand-in programs print, and `typst_ignores`,
/// `cargo_registry_ignores` and `kizz_cache_dir` follow the task's and the
/// caller's environment.
#[test]
fn the_tool_helpers_build_the_expected_commands() -> TestResult {
    let project = Project::new()?;
    project.stand_in("typst")?;
    project.stand_in("podman")?;
    project.stand_in("kizz")?;
    project.kizz_md(
        &[
            ("language/typst.star", &["typst_compile", "typst_ignores"]),
            ("language/rust.star", &["cargo_registry_ignores"]),
            ("tool/container.star", &["container_run", "ssh_agent_args"]),
            ("tool/kizz.star", &[
                "container_kizz",
                "kizz_cache_dir",
                "nested_kizz",
            ]),
        ],
        &format!(
            "out = [\n\
             typst_compile(\"main.typ\", \"out/main.pdf\", root = \".\", inputs = {{\"b\": \"2\", \
             \"a\": \"1\"}}),\n\
             container_run(\"img\", \"ls\", \"-l\", hostname = \"h\", workdir = \"/w\", volumes = \
             [\"/x:/y\"], environment = {{\"B\": None, \"A\": \"1\"}}, extra = [\"--init\"]),\n\
             container_kizz(\"img\", \"build\", \"ci\", project = \"/p\", hostname = \"h\"),\n\
             nested_kizz(\"why\", cache = \"/c\"),\n\
             ]\n\
             print(\"{MARK}\" + json.encode([r.stdout.strip() for r in out] + typst_ignores() + \
             cargo_registry_ignores(cargo_home = \"/c\") + [kizz_cache_dir()] + ssh_agent_args()))"
        ),
    )?;
    let home = project.home.path().to_str().ok_or("not UTF-8")?.to_owned();
    let run = project.build_with(&[("XDG_CACHE_HOME", "relative")])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let cache = project.cache.path().to_str().ok_or("not UTF-8")?;
    assert_eq!(
        run.value()?,
        serde_json::json!([
            "ARGS compile --root . --input a=1 --input b=2 main.typ out/main.pdf",
            "ARGS run --rm --hostname h -v /x:/y -w /w -e A=1 -e B --init img ls -l",
            "ARGS run --rm --hostname h -v /p:/repo:rw -w /repo -e \
             KIZZ_CACHE_DIR=/repo/.cache/kizz/container img kizz build ci",
            "ARGS why",
            format!("{home}/.cache/typst"),
            format!("{home}/.cache/typst/**"),
            "/c/registry",
            "/c/registry/**",
            cache,
        ]),
        "{run:?}"
    );
    Ok(())
}

/// A project that is a Git repository with one commit, and a bare repository
/// in a temporary directory as its remote.
struct Repository {
    /// The project.
    project: Project,
    /// The bare remote repository.
    remote: TempDir,
}

impl Repository {
    /// The repository, with the commit of a tracked `a.txt`.
    fn new() -> TestResult<Self> {
        let project = Project::new()?;
        let remote = tempfile::tempdir()?;
        project.git(remote.path(), &["init", "--quiet", "--bare"])?;
        project.git(&project.root, &["init", "--quiet"])?;
        project.write("a.txt", "one\n")?;
        project.git(&project.root, &["add", "a.txt"])?;
        project.git(&project.root, &["commit", "--quiet", "-m", "one"])?;
        Ok(Self { project, remote })
    }

    /// The remote's path.
    fn remote(&self) -> TestResult<&str> {
        self.remote
            .path()
            .to_str()
            .ok_or_else(|| "not UTF-8".into())
    }

    /// Commit a change of `a.txt`.
    fn commit(&self) -> TestResult {
        self.project.write("a.txt", "two\n")?;
        self.project
            .git(&self.project.root, &["commit", "--quiet", "-am", "two"])?;
        Ok(())
    }

    /// The `HEAD` commit.
    fn head(&self) -> TestResult<String> {
        self.project.git(&self.project.root, &["rev-parse", "HEAD"])
    }

    /// Build a task that calls `function` with [`VERSION`] and the remote, with
    /// empty `network` rules, and prints the tag it returns.
    fn call(
        &self,
        function: &str,
    ) -> TestResult<Run> {
        self.call_with(function, "", "", &[])
    }

    /// [`Repository::call`] with the task's lines `before` ahead of the call,
    /// the arguments `arguments` added to it, and the variables `extra` added
    /// to the explicit environment of the build.
    fn call_with(
        &self,
        function: &str,
        before: &str,
        arguments: &str,
        extra: &[(&str, &str)],
    ) -> TestResult<Run> {
        self.project.kizz_md(
            &[("service/github.star", &[function])],
            &format!(
                "{before}print(\"{MARK}\" + json.encode({function}(\"{VERSION}\", remote = \
                 \"{}\", network = []{arguments})))",
                self.remote()?
            ),
        )?;
        self.project.build_with(extra)
    }

    /// The tag's object locally and in the remote.
    fn tags(&self) -> TestResult<(Option<String>, Option<String>)> {
        Ok((
            self.project.oid(&self.project.root, TAG)?,
            self.project.oid(self.remote.path(), TAG)?,
        ))
    }
}

/// `github_release` tags `HEAD`, pushes the tag, and succeeds again unchanged.
#[test]
fn github_release_tags_and_pushes_and_is_idempotent() -> TestResult {
    let repository = Repository::new()?;
    let head = repository.head()?;
    for _ in 0..2 {
        let run = repository.call("github_release")?;
        assert_eq!(run.status, Some(0), "{run:?}");
        assert_eq!(run.value()?, serde_json::json!("v1.2.3"), "{run:?}");
        assert_eq!(repository.tags()?, (Some(head.clone()), Some(head.clone())));
    }
    Ok(())
}

/// `github_release` refuses a tracked change, and creates no tag.
#[test]
fn github_release_refuses_a_dirty_tree() -> TestResult {
    let repository = Repository::new()?;
    repository.project.write("a.txt", "changed\n")?;
    let run = repository.call("github_release")?;
    assert_ne!(run.status, Some(0), "{run:?}");
    assert!(
        run.says("Commit tracked changes before releasing v1.2.3"),
        "{run:?}"
    );
    assert_eq!(repository.tags()?, (None, None));
    Ok(())
}

/// `github_release` refuses a local tag on another commit, and pushes nothing.
#[test]
fn github_release_refuses_a_tag_on_another_commit() -> TestResult {
    let repository = Repository::new()?;
    let first = repository.head()?;
    repository
        .project
        .git(&repository.project.root, &["tag", "v1.2.3"])?;
    repository.commit()?;
    let run = repository.call("github_release")?;
    assert_ne!(run.status, Some(0), "{run:?}");
    assert!(
        run.says("Local tag v1.2.3 points to another commit"),
        "{run:?}"
    );
    assert_eq!(repository.tags()?, (Some(first), None));
    Ok(())
}

/// `github_unrelease` removes a released tag from the remote and the local
/// repository, and then, with no tag anywhere, succeeds and changes nothing.
#[test]
fn github_unrelease_removes_the_tag_and_is_clean_when_absent() -> TestResult {
    let repository = Repository::new()?;
    let run = repository.call("github_release")?;
    assert_eq!(run.status, Some(0), "{run:?}");
    for _ in 0..2 {
        let run = repository.call("github_unrelease")?;
        assert_eq!(run.status, Some(0), "{run:?}");
        assert_eq!(run.value()?, serde_json::json!("v1.2.3"), "{run:?}");
        assert_eq!(repository.tags()?, (None, None));
    }
    Ok(())
}

/// `github_unrelease` refuses local and remote tags on different commits, and
/// keeps both.
#[test]
fn github_unrelease_refuses_differing_tags() -> TestResult {
    let repository = Repository::new()?;
    let first = repository.head()?;
    let run = repository.call("github_release")?;
    assert_eq!(run.status, Some(0), "{run:?}");
    repository.commit()?;
    let second = repository.head()?;
    repository
        .project
        .git(&repository.project.root, &["tag", "-f", "v1.2.3"])?;
    let run = repository.call("github_unrelease")?;
    assert_ne!(run.status, Some(0), "{run:?}");
    assert!(
        run.says("Local and remote tags differ for v1.2.3"),
        "{run:?}"
    );
    assert_eq!(repository.tags()?, (Some(second), Some(first)));
    Ok(())
}

/// The C source of `client`. It connects a stream socket to the Unix socket at
/// each argument's path, in order, and exits with 0 when every connection
/// succeeded, 1 when the first that failed was refused with `ECONNREFUSED`, and
/// 3 on any other failure.
const UNIX_CLIENT: &str = "#include <errno.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>

int main(int argc, char **argv) {
    int failed = 0;
    for (int i = 1; i < argc; i++) {
        int fd = socket(AF_UNIX, SOCK_STREAM, 0);
        struct sockaddr_un address;
        memset(&address, 0, sizeof address);
        address.sun_family = AF_UNIX;
        strncpy(address.sun_path, argv[i], sizeof address.sun_path - 1);
        if (connect(fd, (struct sockaddr *)&address, sizeof address) != 0 && failed == 0) {
            failed = errno;
        }
    }
    return failed == 0 ? 0 : failed == ECONNREFUSED ? 1 : 3;
}
";

/// Build the program `client` of [`UNIX_CLIENT`] in the project with `cc`,
/// outside kizz.
fn unix_client(project: &Project) -> TestResult {
    project.write("client.c", UNIX_CLIENT)?;
    let status = Command::new("cc")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir(&project.root)
        .args(["-o", "client", "client.c"])
        .status()?;
    if !status.success() {
        return Err(format!("cc failed: {status}").into());
    }
    Ok(())
}

/// A listener at `path` that accepts without blocking.
fn listener(path: &Path) -> TestResult<UnixListener> {
    let listener = UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Whether `listener` has a connection waiting, which this accepts.
fn accepted(listener: &UnixListener) -> TestResult<bool> {
    match listener.accept() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// The globs that `ssh_agent_sockets` returns after the caller's agent socket.
const SSH_AGENT_GLOBS: [&str; 3] = [
    "/run/user/*/ssh-agent.socket",
    "/tmp/ssh-*/agent.*",
    "/run/user/*/gnupg/S.gpg-agent.ssh",
];

/// `resolver_sockets` returns the sockets of `systemd-resolved` and `nscd`
/// under `/run` and `/var/run`, and a `run()` accepts them as `sockets`
/// patterns.
#[test]
fn resolver_sockets_returns_the_four_paths_as_patterns() -> TestResult {
    let project = Project::new()?;
    project.kizz_md(
        &[("os/linux.star", &["resolver_sockets"])],
        &format!(
            "run(\"true\", sockets = resolver_sockets(), expect = [0])\nprint(\"{MARK}\" + \
             json.encode(resolver_sockets()))"
        ),
    )?;
    let run = project.build()?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        run.value()?,
        serde_json::json!([
            "/run/systemd/resolve/io.systemd.Resolve",
            "/var/run/systemd/resolve/io.systemd.Resolve",
            "/run/nscd/socket",
            "/var/run/nscd/socket",
        ]),
        "{run:?}"
    );
    Ok(())
}

/// `ssh_agent_sockets` with `SSH_AUTH_SOCK` unset returns the three globs.
#[test]
fn ssh_agent_sockets_without_an_agent_returns_the_globs() -> TestResult {
    let project = Project::new()?;
    project.kizz_md(
        &[("os/linux.star", &["ssh_agent_sockets"])],
        &format!(
            "run(\"true\", sockets = ssh_agent_sockets(), expect = [0])\nprint(\"{MARK}\" + \
             json.encode(ssh_agent_sockets()))"
        ),
    )?;
    let run = project.build()?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.value()?, serde_json::json!(SSH_AGENT_GLOBS), "{run:?}");
    Ok(())
}

/// `ssh_agent_sockets` leaves out a relative `SSH_AUTH_SOCK`, which is not a
/// valid `sockets` pattern: it returns the three globs, and a `run()` with them
/// succeeds.
#[test]
fn ssh_agent_sockets_leaves_out_a_relative_agent_path() -> TestResult {
    let project = Project::new()?;
    project.kizz_md(
        &[("os/linux.star", &["ssh_agent_sockets"])],
        &format!(
            "run(\"true\", sockets = ssh_agent_sockets(), expect = [0])\nprint(\"{MARK}\" + \
             json.encode(ssh_agent_sockets()))"
        ),
    )?;
    let run = project.build_with(&[("SSH_AUTH_SOCK", "agent.sock")])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.value()?, serde_json::json!(SSH_AGENT_GLOBS), "{run:?}");
    Ok(())
}

/// `ssh_agent_sockets` puts the value of `SSH_AUTH_SOCK` first, with its glob
/// characters escaped: a step with the list connects to a listener at exactly
/// that path, and is refused at a sibling path that the unescaped value would
/// match as a glob.
#[test]
fn ssh_agent_sockets_escapes_the_agent_path() -> TestResult {
    let project = Project::new()?;
    unix_client(&project)?;
    let agent = project.root.join("a*b[c]?{d}.sock");
    let sibling = project.root.join("a-bc-d.sock");
    let agent_listener = listener(&agent)?;
    let sibling_listener = listener(&sibling)?;
    let agent_text = agent.to_str().ok_or("not UTF-8")?;
    let sibling_text = sibling.to_str().ok_or("not UTF-8")?;
    project.kizz_md(
        &[("os/linux.star", &["ssh_agent_sockets"])],
        &format!(
            "run(\"./client\", \"{agent_text}\", sockets = ssh_agent_sockets(), expect = \
             [0])\nrun(\"./client\", \"{sibling_text}\", sockets = ssh_agent_sockets(), expect = \
             [1])\nprint(\"{MARK}\" + json.encode(ssh_agent_sockets()))"
        ),
    )?;
    let run = project.build_with(&[("SSH_AUTH_SOCK", agent_text)])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let root = project.root.to_str().ok_or("not UTF-8")?;
    let mut expected = vec![format!(r"{root}/a\*b\[c\]\?\{{d\}}.sock")];
    expected.extend(SSH_AGENT_GLOBS.iter().map(|glob| (*glob).to_owned()));
    assert_eq!(run.value()?, serde_json::json!(expected), "{run:?}");
    assert!(accepted(&agent_listener)?, "the agent accepted nothing");
    assert!(
        !accepted(&sibling_listener)?,
        "the sibling accepted a connection"
    );
    Ok(())
}

/// The number of connections that `listener` has waiting, which this accepts.
fn accepts(listener: &UnixListener) -> TestResult<usize> {
    let mut count: usize = 0;
    while accepted(listener)? {
        count = count.saturating_add(1);
    }
    Ok(count)
}

/// A [`Repository`] with an SSH agent stand-in: a listener at `agent.sock` in
/// the project, and a `git` wrapper first on `PATH` that, when `SSH_AUTH_SOCK`
/// is set, as it is only in the tasks, connects to its socket with `client`,
/// appends the Git subcommand and the client's exit status to `git.log` of the
/// project, and, as an SSH remote would without its agent, fails `push` and
/// `ls-remote` when the connection failed, before it runs the system's `git`.
struct Agent {
    /// The repository.
    repository: Repository,
    /// The listener at the agent's socket.
    listener: UnixListener,
    /// The agent's socket, as text.
    socket: String,
}

impl Agent {
    /// The repository, the listener, the wrapper and `client`.
    fn new() -> TestResult<Self> {
        let repository = Repository::new()?;
        let project = &repository.project;
        unix_client(project)?;
        let path = project.root.join("agent.sock");
        let listener = listener(&path)?;
        let socket = path.to_str().ok_or("not UTF-8")?.to_owned();
        let git = ["/usr/bin/git", "/bin/git"]
            .into_iter()
            .find(|git| Path::new(git).exists())
            .ok_or("no system git")?;
        let root = project.root.to_str().ok_or("not UTF-8")?;
        let wrapper = project.bin.path().join("git");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\n[ -n \"$SSH_AUTH_SOCK\" ] || exec {git} \"$@\"\n{root}/client \
                 \"$SSH_AUTH_SOCK\"\nstatus=$?\necho \"$1 $status\" >> {root}/git.log\nif [ \
                 \"$status\" != 0 ] && {{ [ \"$1\" = push ] || [ \"$1\" = ls-remote ]; }}; then\n    \
                 echo 'the SSH agent refused' >&2\n    exit 128\nfi\nexec {git} \"$@\"\n"
            ),
        )?;
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755))?;
        Ok(Self {
            repository,
            listener,
            socket,
        })
    }

    /// Build a task that inherits `SSH_AUTH_SOCK`, set to the agent's socket,
    /// and calls `function`, with `sockets` naming that socket when `allowed`.
    fn call(
        &self,
        function: &str,
        allowed: bool,
    ) -> TestResult<Run> {
        let arguments = if allowed {
            format!(", sockets = [\"{}\"]", self.socket)
        } else {
            String::new()
        };
        self.repository
            .call_with(function, "env.inherit(\"SSH_AUTH_SOCK\")\n", &arguments, &[
                ("SSH_AUTH_SOCK", &self.socket),
            ])
    }

    /// The lines of `git.log`, `<subcommand> <client status>` each, which this
    /// then removes.
    fn log(&self) -> TestResult<Vec<String>> {
        let path = self.repository.project.root.join("git.log");
        let lines = fs::read_to_string(&path)?
            .lines()
            .map(str::to_owned)
            .collect();
        fs::remove_file(path)?;
        Ok(lines)
    }
}

/// Whether every line of `log` of a remote command, `push` or `ls-remote`,
/// has the status `remote`, every other line has the status `local`, and the
/// subcommands of the remote lines are `expected`, in order.
fn logged(
    log: &[String],
    remote: &str,
    local: &str,
    expected: &[&str],
) -> bool {
    let mut remotes = Vec::new();
    for line in log {
        let Some((subcommand, status)) = line.split_once(' ') else {
            return false;
        };
        if matches!(subcommand, "push" | "ls-remote") {
            remotes.push(subcommand);
            if status != remote {
                return false;
            }
        } else if status != local {
            return false;
        }
    }
    remotes == expected
}

/// `github_release` and `github_unrelease` pass `sockets` to `git push` and
/// `git ls-remote` only: with the agent's socket allowed, those reach the
/// agent and succeed, while every local `git` command is refused the socket
/// (`ECONNREFUSED`, the client's status 1).
#[test]
fn the_release_helpers_pass_sockets_to_the_remote_commands_only() -> TestResult {
    let agent = Agent::new()?;
    let head = agent.repository.head()?;
    let run = agent.call("github_release", true)?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(agent.repository.tags()?, (Some(head.clone()), Some(head)));
    let log = agent.log()?;
    assert!(logged(&log, "0", "1", &["push"]), "{log:?}");
    assert_eq!(accepts(&agent.listener)?, 1, "{run:?}");

    let run = agent.call("github_unrelease", true)?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(agent.repository.tags()?, (None, None));
    let log = agent.log()?;
    assert!(logged(&log, "0", "1", &["ls-remote", "push"]), "{log:?}");
    assert_eq!(accepts(&agent.listener)?, 2, "{run:?}");
    Ok(())
}

/// Without `sockets`, the release helpers' `git push` and `git ls-remote` are
/// refused the agent's socket softly (`ECONNREFUSED`), so they fail, and `kizz
/// why` lists the refused socket.
#[test]
fn the_release_helpers_without_sockets_are_refused_the_agent() -> TestResult {
    let agent = Agent::new()?;
    let head = agent.repository.head()?;
    let run = agent.call("github_release", false)?;
    assert_ne!(run.status, Some(0), "{run:?}");
    assert!(run.says("the SSH agent refused"), "{run:?}");
    assert_eq!(agent.repository.tags()?, (Some(head), None));
    let log = agent.log()?;
    assert!(logged(&log, "1", "1", &["push"]), "{log:?}");
    assert_eq!(accepts(&agent.listener)?, 0, "{run:?}");
    let why = agent.repository.project.kizz(&["why", "kizz.md:3"], &[])?;
    assert_eq!(why.status, Some(0), "{why:?}");
    assert!(
        why.stdout
            .contains("    sockets refused:\n      Unix socket `agent.sock`: add it to sockets"),
        "{why:?}"
    );

    let run = agent.call("github_unrelease", false)?;
    assert_ne!(run.status, Some(0), "{run:?}");
    let log = agent.log()?;
    assert!(logged(&log, "1", "1", &["ls-remote"]), "{log:?}");
    assert_eq!(accepts(&agent.listener)?, 0, "{run:?}");
    Ok(())
}
