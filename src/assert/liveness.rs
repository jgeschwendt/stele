//! Liveness (§4.6): every declared command resolves to a runner task, builtin or
//! executable, and with `--run-commands` exits zero.

use super::{Context, Finding};
use crate::config::AssertionClass;
use crate::model::{Result, SteleError};
use serde_json::Value;
use std::collections::BTreeSet;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::mem;
use std::path::Path;
use std::process::{Command, Stdio};

/// The maximum bytes of a failed command's captured output folded into its finding.
///
/// §4.6: a runaway command's output cannot bloat the findings payload unboundedly. The
/// TAIL is kept — the error a command dies on is almost always its last output.
const CAPTURED_OUTPUT_CAP: usize = 4096;

/// The `mix` builtin tasks (§4.6): the stock Mix tasks `mix help` lists (Elixir 1.20.2,
/// archive tasks such as `hex.*`/`phx.*` excluded) plus `docs` and `loadpaths`; anything
/// else must be a `mix.exs` alias to resolve. Alpha-sorted.
const MIX_BUILTINS: [&str; 43] = [
    "app.config",
    "app.start",
    "app.tree",
    "archive",
    "archive.build",
    "archive.install",
    "archive.uninstall",
    "clean",
    "cmd",
    "compile",
    "deps",
    "deps.clean",
    "deps.compile",
    "deps.get",
    "deps.tree",
    "deps.unlock",
    "deps.update",
    "do",
    "docs",
    "escript",
    "escript.build",
    "escript.install",
    "escript.uninstall",
    "eval",
    "format",
    "help",
    "loadconfig",
    "loadpaths",
    "local",
    "local.hex",
    "local.rebar",
    "new",
    "profile.cprof",
    "profile.eprof",
    "profile.fprof",
    "profile.tprof",
    "release",
    "release.init",
    "run",
    "source",
    "test",
    "test.coverage",
    "xref",
];

/// The `cargo` builtin subcommands (§4.6): those with a man page in the toolchain's
/// share/man/man1, the built-in aliases `cargo --list` names (b, c, d, r, rm, t), and the
/// rustup components `clippy`/`fmt`; anything else must be a `.cargo/config.toml`
/// `[alias]`. Alpha-sorted.
const CARGO_BUILTINS: [&str; 43] = [
    "add",
    "b",
    "bench",
    "build",
    "c",
    "check",
    "clean",
    "clippy",
    "d",
    "doc",
    "fetch",
    "fix",
    "fmt",
    "generate-lockfile",
    "help",
    "info",
    "init",
    "install",
    "locate-project",
    "login",
    "logout",
    "metadata",
    "new",
    "owner",
    "package",
    "pkgid",
    "publish",
    "r",
    "remove",
    "report",
    "rm",
    "run",
    "rustc",
    "rustdoc",
    "search",
    "t",
    "test",
    "tree",
    "uninstall",
    "update",
    "vendor",
    "version",
    "yank",
];

/// The shell builtins the liveness resolver (§4.6) treats as always-resolved — rung (a),
/// ahead of PATH. A builtin is executed directly by the shell and has no executable file
/// to find on `PATH`, so PATH resolution would false-flag it; worse, some hosts ship a
/// PATH shim for a builtin (macOS `/usr/bin/cd`) and others do not, making resolution
/// platform-dependent. This is the 15 POSIX.1-2017 special built-ins (§2.14) plus the
/// ubiquitous regular built-ins standardized in the Shell & Utilities volume — `colon`
/// and `dot` appear as their command tokens `:` and `.`, `test` as both `test` and `[`.
/// Arguments past the first token are not inspected, consistent with the rest of §4.6.
/// Source: `pubs.opengroup.org/onlinepubs/9699919799/utilities/V3_chap02.html#tag_18_14`
/// (special built-ins) + .../`V3_chap04.html` (alias, bg, cd, command, echo, false, fg,
/// getopts, hash, jobs, printf, pwd, read, test, true, type, ulimit, umask, unalias,
/// wait). Alpha-sorted (ASCII).
const SHELL_BUILTINS: [&str; 36] = [
    ".", ":", "[", "alias", "bg", "break", "cd", "command", "continue", "echo", "eval", "exec",
    "exit", "export", "false", "fg", "getopts", "hash", "jobs", "printf", "pwd", "read",
    "readonly", "return", "set", "shift", "test", "times", "trap", "true", "type", "ulimit",
    "umask", "unalias", "unset", "wait",
];

/// Runner manifests detected at the repo root (§4.6).
///
/// `Some(set)` means the runner is present (its manifest exists) with that set of
/// resolvable task/script/recipe names; `None` means absent — a command naming that runner
/// falls back to PATH resolution. Builtin subcommands (mix, cargo) are static
/// ([`MIX_BUILTINS`]/[`CARGO_BUILTINS`]); the sets carry only the manifest-declared names
/// (aliases, scripts, recipes).
struct Runners {
    /// `.cargo/config.toml` `[alias]` keys (§4.6); `Some` (possibly empty) iff
    /// `Cargo.toml` exists at the root, `None` otherwise.
    cargo_aliases: Option<BTreeSet<String>>,
    /// `justfile` recipe names (§4.6), `None` when absent.
    just_recipes: Option<BTreeSet<String>>,
    /// `mix.exs` alias keys (§4.6), `None` when absent.
    mix: Option<BTreeSet<String>>,
    /// Root `package.json` `scripts` keys (§4.6), `None` when absent.
    node_scripts: Option<BTreeSet<String>>,
}

/// The liveness class (§4.6).
///
/// For every declared command on every node: parse it into shell-operator-separated
/// segments and RESOLVE each segment's executable (always); and when `ctx.run_commands` is
/// set, additionally EXECUTE the whole command from the repo root, reporting a non-zero
/// exit. Resolution reads runner manifests once up front.
#[expect(
    clippy::single_call_fn,
    reason = "the class entry the dispatcher in mod.rs calls"
)]
pub(super) fn liveness(ctx: &Context<'_>) -> Result<Vec<Finding>> {
    let runners = Runners {
        cargo_aliases: read_manifest(ctx.root, "Cargo.toml").map(|_| parse_cargo_aliases(ctx.root)),
        // the justfile source honors the two common casings (`justfile`, `Justfile`)
        just_recipes: read_manifest(ctx.root, "justfile")
            .or_else(|| read_manifest(ctx.root, "Justfile"))
            .map(|source| parse_just_recipes(&source)),
        mix: read_manifest(ctx.root, "mix.exs").map(|source| parse_mix_aliases(&source)),
        node_scripts: read_manifest(ctx.root, "package.json")
            .map(|source| parse_npm_scripts(&source)),
    };
    let path_env = env::var_os("PATH");
    let mut findings = Vec::new();
    for node in &ctx.graph.nodes {
        for (name, command) in &node.commands {
            // Shell operators split a command string into independently-resolved
            // segments. A deliberately small POSIX-flavored splitter — NOT a shell: it
            // honors single quotes (fully literal), double quotes (literal with `\`
            // escaping the next char) and backslash escapes, and splits on the unquoted
            // `&&`, `||`, `|`, `;`. It does NOT expand variables, substitutions, globs,
            // tildes or braces; redirections, `&` backgrounding and subshell parentheses
            // land as ordinary tokens (never the first, which is all resolution reads).
            let mut segments = Vec::new();
            let mut current = String::new();
            let mut quote: Option<char> = None;
            let mut chars = command.chars().peekable();
            while let Some(ch) = chars.next() {
                if let Some(open) = quote {
                    current.push(ch);
                    if open == '"'
                        && ch == '\\'
                        && let Some(escaped) = chars.next()
                    {
                        current.push(escaped);
                    } else if ch == open {
                        quote = None;
                    }
                    continue;
                }
                // a doubled `&&`/`||` is one operator: the second char is consumed
                let paired = matches!(ch, '&' | '|') && chars.next_if_eq(&ch).is_some();
                match ch {
                    '\\' => {
                        current.push(ch);
                        current.extend(chars.next());
                    }
                    '\'' | '"' => {
                        current.push(ch);
                        quote = Some(ch);
                    }
                    _ if paired || matches!(ch, ';' | '|') => {
                        // a trailing `;` leaves an empty segment, dropped
                        let trimmed = current.trim();
                        if !trimmed.is_empty() {
                            segments.push(trimmed.to_owned());
                        }
                        current.clear();
                    }
                    _ => current.push(ch),
                }
            }
            let trimmed = current.trim();
            if !trimmed.is_empty() {
                segments.push(trimmed.to_owned());
            }

            for segment in segments {
                if let Some(reason) =
                    resolve_segment(ctx.root, path_env.as_deref(), &runners, &segment)
                {
                    // the §8.6b unresolved-command finding: the node id and command name
                    // identify the declaration; the segment is the exact
                    // operator-delimited piece that failed to resolve
                    findings.push(Finding::error(
                        AssertionClass::Liveness,
                        Some(node.id.clone()),
                        format!("command {} :{name} → `{segment}` — {reason}", node.id),
                    ));
                }
            }
            if ctx.run_commands
                && let Some((code, captured)) = execute_command(ctx.root, command)?
            {
                // the `--run-commands` execution finding (§4.6): the child's captured
                // output folds in as a detail so the diagnostic is preserved WITHOUT
                // leaking onto the engine's own stdout — the §5.3 `--json` envelope
                // stays a single object
                let finding = Finding::error(
                    AssertionClass::Liveness,
                    Some(node.id.clone()),
                    format!("command {} :{name} → `{command}` — exited {code}", node.id),
                );
                findings.push(if captured.is_empty() {
                    finding
                } else {
                    finding.detail(format!("captured output:\n{captured}"))
                });
            }
        }
    }
    Ok(findings)
}

/// Execute `command` from the repo root via `sh -c` (§4.6).
///
/// Returns `Some((code, captured output))` on a non-zero exit (code `-1` when a signal
/// killed it) and `None` on success. The child's stdout AND stderr are CAPTURED (never
/// inherited) so nothing the command prints reaches the engine's stdout — the §5.3
/// single-JSON-object contract holds under `--json`; the captured bytes fold into the
/// finding instead. stdin is `/dev/null` so a command that reads input cannot hang the
/// check. Spawn failure is an internal error (§5.3 exit 3). NO sandbox: the command runs
/// with the engine's full environment, scoped only to the repo root as its cwd (§4.6).
#[expect(
    clippy::single_call_fn,
    reason = "lazy: runs only under `check --run-commands`"
)]
fn execute_command(root: &Path, command: &str) -> Result<Option<(i32, String)>> {
    let output = Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|err| SteleError::internal(format!("run `sh -c {command:?}`: {err}")))?;
    if output.status.success() {
        return Ok(None);
    }
    // stdout then stderr in one display string, trimmed and capped to the trailing
    // CAPTURED_OUTPUT_CAP bytes so a noisy command cannot bloat the finding
    let streams = [output.stdout.as_slice(), output.stderr.as_slice()].map(String::from_utf8_lossy);
    let texts: Vec<&str> = streams
        .iter()
        .map(|stream| stream.trim())
        .filter(|text| !text.is_empty())
        .collect();
    let folded = texts.join("\n");
    // snap up to a char boundary so the truncation never splits a UTF-8 sequence
    let captured = if folded.len() <= CAPTURED_OUTPUT_CAP {
        folded
    } else {
        format!(
            "…{}",
            folded
                .get(folded.ceil_char_boundary(folded.len().saturating_sub(CAPTURED_OUTPUT_CAP))..)
                .unwrap_or_default()
        )
    };
    Ok(Some((output.status.code().unwrap_or(-1), captured)))
}

/// A repo-root manifest's text, or `None` when it does not exist (a read error on an
/// existing file degrades to "present but empty" via the caller's parse, not to absent).
fn read_manifest(root: &Path, name: &str) -> Option<String> {
    fs::read_to_string(root.join(name)).ok()
}

/// Resolve one command segment's executable (§4.6).
///
/// Returns `None` when it resolves and `Some(reason)` when it does not. The segment is
/// word-split resolving quotes and backslash escapes to their literal content (a
/// quoted-empty word `''` still yields an empty token); leading `VAR=value` assignments
/// are skipped and the first remaining token is the executable. A DETECTED runner name
/// (mix/cargo/just/npm/pnpm/yarn) resolves through its task list; every other first token
/// resolves on PATH or as a repo-relative executable file. Arguments past the subcommand
/// are NOT resolved (§4.6).
#[expect(
    clippy::single_call_fn,
    reason = "run per segment from the class's nested loops; too long to inline there"
)]
fn resolve_segment(
    root: &Path,
    path_env: Option<&OsStr>,
    runners: &Runners,
    segment: &str,
) -> Option<&'static str> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut chars = segment.chars();
    while let Some(ch) = chars.next() {
        if ch.is_whitespace() {
            if started {
                tokens.push(mem::take(&mut current));
                started = false;
            }
            continue;
        }
        started = true;
        match ch {
            '\\' => current.extend(chars.next()),
            '\'' => current.extend(chars.by_ref().take_while(|&inner| inner != '\'')),
            '"' => {
                while let Some(inner) = chars.next().filter(|&quoted| quoted != '"') {
                    current.push(if inner == '\\' {
                        chars.next().unwrap_or(inner)
                    } else {
                        inner
                    });
                }
            }
            _ => current.push(ch),
        }
    }
    if started {
        tokens.push(current);
    }
    // drop leading `NAME=value` assignments (a POSIX name `[A-Za-z_][A-Za-z0-9_]*`)
    let words: Vec<&str> = tokens
        .iter()
        .map(String::as_str)
        .skip_while(|token| {
            token.split_once('=').is_some_and(|(name, _)| {
                name.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_')
                    && name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            })
        })
        .collect();
    let first = *words.first()?;
    // Rung (a): a shell builtin resolves unconditionally — it has no executable file to
    // find on PATH, so PATH resolution would false-flag it. `cd` in particular ships as
    // `/usr/bin/cd` on macOS but is builtin-only on Linux, which made resolution
    // platform-dependent (a false liveness finding on CI hosts only) before this rung.
    if SHELL_BUILTINS.contains(&first) {
        return None;
    }
    let sub = words.get(1).copied();

    // `Some(verdict)` when `first` names a detected runner; `None` falls through to PATH
    let by_runner = match first {
        "mix" => runners.mix.as_ref().map(|aliases| {
            sub.filter(|task| !MIX_BUILTINS.contains(task) && !aliases.contains(*task))
                .map(|_| "task not found in mix.exs")
        }),
        "cargo" => runners.cargo_aliases.as_ref().map(|aliases| {
            sub.filter(|task| !CARGO_BUILTINS.contains(task) && !aliases.contains(*task))
                .map(|_| "subcommand not found (not a cargo builtin or .cargo/config.toml alias)")
        }),
        "just" => runners.just_recipes.as_ref().map(|recipes| {
            sub.filter(|recipe| !recipes.contains(*recipe))
                .map(|_| "recipe not found in justfile")
        }),
        // `<runner> run <script>` checks the scripts table; any other subcommand (`npm ci`,
        // `pnpm install`, a `pnpm <script>` shorthand) is treated as a runner builtin and
        // resolves leniently — the strict check is the `run` form, which is what a stale
        // script key trips (§4.6). This avoids false positives on the many package-manager
        // builtins we do not enumerate.
        "npm" | "pnpm" | "yarn" => runners.node_scripts.as_ref().map(|scripts| {
            words
                .get(2)
                .copied()
                .filter(|script| sub == Some("run") && !scripts.contains(*script))
                .map(|_| "script not found in package.json")
        }),
        _ => None,
    };
    // Not a detected runner: PATH, then a repo-relative executable file. A path (contains
    // `/`) resolves only as a repo-relative executable file; a bare name resolves on PATH
    // or, as a fallback, as a repo-relative executable file. An unset PATH resolves nothing.
    by_runner.unwrap_or_else(|| {
        let executable = if first.contains('/') {
            is_executable_file(&root.join(first))
        } else {
            path_env
                .into_iter()
                .flat_map(env::split_paths)
                .any(|dir| is_executable_file(&dir.join(first)))
                || is_executable_file(&root.join(first))
        };
        (!executable).then_some("not found on PATH or as a repo-relative executable")
    })
}

/// Whether `path` is a regular file with an executable bit set. On non-Unix the bit is
/// unobservable, so any existing regular file counts (§4.6).
fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path).is_ok_and(|meta| {
        #[cfg(unix)]
        let executable = meta.permissions().mode() & 0o111 != 0;
        #[cfg(not(unix))]
        let executable = true;
        meta.is_file() && executable
    })
}

/// Extract `mix.exs` alias keys (§4.6) by a textual scan of the `aliases do … end` block.
///
/// The aliases are runtime Elixir data, so this reads the keys of the returned keyword
/// list rather than evaluating it. A key is `"quoted.key":` or `bareword:` at the head of
/// a list entry (a bare list element, `[`, a closing `]` has none); deleting the
/// `"ecto.reset":` line un-resolves `mix ecto.reset` (EXAMPLE 8.6b).
#[expect(
    clippy::single_call_fn,
    reason = "lazy: runs only when `mix.exs` exists"
)]
fn parse_mix_aliases(source: &str) -> BTreeSet<String> {
    source
        .split_once("aliases do")
        .map_or("", |(_, block)| block)
        .lines()
        .skip(1)
        .map(str::trim)
        .take_while(|line| *line != "end")
        .filter_map(|line| {
            if let Some(rest) = line.strip_prefix('"') {
                let (key, after) = rest.split_once('"')?;
                after.trim_start().starts_with(':').then(|| key.to_owned())
            } else {
                let (key, _) = line.split_once(':')?;
                (!key.is_empty()
                    && key
                        .chars()
                        .all(|ch| ch.is_alphanumeric() || ch == '_' || ch == '.'))
                .then(|| key.to_owned())
            }
        })
        .collect()
}

/// Extract the `scripts` object's keys from a root `package.json` (§4.6).
///
/// Malformed JSON or an absent/non-object `scripts` field yields the empty set.
#[expect(
    clippy::single_call_fn,
    reason = "lazy: runs only when `package.json` exists"
)]
fn parse_npm_scripts(source: &str) -> BTreeSet<String> {
    serde_json::from_str::<Value>(source)
        .ok()
        .and_then(|json| {
            json.get("scripts")
                .and_then(Value::as_object)
                .map(|scripts| scripts.keys().cloned().collect())
        })
        .unwrap_or_default()
}

/// Extract `[alias]` keys from `.cargo/config.toml` (or the extensionless `.cargo/config`).
///
/// §4.6: called only when `Cargo.toml` exists; a missing/malformed config yields the
/// empty set (builtins still resolve via [`CARGO_BUILTINS`]).
#[expect(
    clippy::single_call_fn,
    reason = "lazy: runs only when `Cargo.toml` exists"
)]
fn parse_cargo_aliases(root: &Path) -> BTreeSet<String> {
    [".cargo/config.toml", ".cargo/config"]
        .into_iter()
        .find_map(|name| read_manifest(root, name))
        .and_then(|text| toml::from_str::<toml::Value>(&text).ok())
        .and_then(|value| {
            let table = value.get("alias")?.as_table()?;
            Some(table.keys().cloned().collect())
        })
        .unwrap_or_default()
}

/// Extract recipe names from a justfile (§4.6).
///
/// An unindented line whose name (up to its first `:`, a quiet `@` dropped) is a recipe
/// head. Of the `name := value` lines only `alias name := recipe` names one; recipe
/// parameters after the name are ignored. Blank lines, `set …` directives and `#` comments
/// need no rule: they carry no `:`, or a head that is not a recipe name.
#[expect(
    clippy::single_call_fn,
    reason = "lazy: runs only when a justfile exists"
)]
fn parse_just_recipes(source: &str) -> BTreeSet<String> {
    source
        .lines()
        .filter(|line| !line.starts_with([' ', '\t']))
        .filter_map(|line| line.split_once(':'))
        .filter_map(|(head, rest)| {
            let mut words = head.split_whitespace();
            match (words.next()?, rest.starts_with('=')) {
                ("alias", true) => words.next(),
                (name, false) => Some(name.strip_prefix('@').unwrap_or(name)),
                _ => None,
            }
        })
        .filter(|name| {
            name.chars()
                .all(|ch| ch.is_alphanumeric() || ch == '_' || ch == '-')
        })
        .map(str::to_owned)
        .collect()
}
