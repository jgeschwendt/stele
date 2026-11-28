//! The §4 assertion suite behind `check`.
//!
//! `check` runs it over the rebuilt graph after the lock byte-compare (§5.3); any
//! [`Finding`] exits 1, "repo out of spec". This module owns the finding model with its
//! human (EXAMPLE §8 gallery) and `--json` (§5.3) renders, the [`Context`] every class
//! reads, the class dispatch honoring `--only` (§5.1) and `check.disable` (§3.4). Each
//! class lives in its own submodule.

mod budget;
mod exhaustiveness;
mod freshness;
mod liveness;
mod referential;
mod structural;

pub(crate) use budget::tokenizer;
pub(crate) use exhaustiveness::IGNORED_DIRS;
pub(crate) use freshness::blame;
pub(crate) use structural::write_freeze;

use crate::config::{AssertionClass, Config};
use crate::git;
use crate::lock::Lock;
use crate::model::{Graph, Result};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The six assertion classes in §4 declaration order (§4.1 referential … §4.6 liveness).
///
/// Order is meaningful — findings are reported in this order, matching the EXAMPLE §8
/// gallery — so it is deliberately NOT alpha-sorted.
pub const ALL_CLASSES: [AssertionClass; 6] = [
    AssertionClass::Referential,
    AssertionClass::Structural,
    AssertionClass::Exhaustiveness,
    AssertionClass::Budget,
    AssertionClass::Freshness,
    AssertionClass::Liveness,
];

/// A finding's severity (§5.3).
///
/// Every finding is an error; the enum leaves room for a future warn tier without
/// reshaping the envelope.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Severity {
    /// A violation that fails the check.
    Error,
}

/// Everything an assertion class reads.
///
/// The rebuilt graph plus the check-time config (§3.4), the `.steleignore`-filtered
/// tracked file set (§4.3 exhaustiveness scope), and the committed lock — the sole
/// carrier of `verified {sha, digest}` on the check path (§4.5; `build` stamps it,
/// `check` never re-stamps, so the rebuilt graph's claims carry no watermark and
/// freshness reads it from here).
#[derive(Debug)]
#[non_exhaustive]
pub struct Context<'src> {
    /// The committed lock, the check path's only watermark carrier.
    pub committed: &'src Lock,
    /// The check-time config (§3.4).
    pub config: &'src Config,
    /// The rebuilt graph under check.
    pub graph: &'src Graph,
    /// The graph home (§3.5) holding the engine's artifacts — here the `--freeze`
    /// baseline. Equal to [`Self::root`] in normal mode.
    pub home: &'src Path,
    /// The work tree every class but budget reads code from.
    pub root: &'src Path,
    /// `check --run-commands` (§4.6): additionally EXECUTE each declared command from
    /// the repo root (the off-by-default bonfires tier). Resolution runs regardless.
    pub run_commands: bool,
    /// The directory each node's `source` path (§3.1) resolves against for the budget
    /// class's file reads (§4.4). Equal to [`Self::root`] in normal mode; the overlay
    /// `<home>/.stele/tree` in undercover mode (§3.5), where node sources live off the
    /// work tree. Every other class reads code from [`Self::root`] (the work tree).
    pub source_root: &'src Path,
    /// The `.steleignore`-filtered tracked files, the §4.3 scan roster.
    pub tracked: &'src [PathBuf],
}

/// One assertion finding (§4, §5.3).
///
/// `details` are human-only enrichment lines (the gallery's context lines, e.g. "claim …
/// is now unanchored"); the `--json` envelope carries only `{class, severity, node,
/// message, fix, locations}`. `profile` is the §4.4 budget sub-label
/// (`codex`/`node`/`claude`): the class stays `budget` for `--only`/`disable`/`json`
/// (§3.4/§5.1), while the human render prints `budget[codex]` and the JSON message
/// carries the `[codex]` prefix so the profile is machine-visible.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Finding {
    /// The assertion class that raised it.
    pub class: AssertionClass,
    /// Human-only context lines under the headline.
    pub details: Vec<String>,
    /// The suggested remedy, when one exists.
    pub fix: Option<String>,
    /// Where the finding points (§5.3 `findings[].locations[]`).
    pub locations: Vec<Location>,
    /// The headline.
    pub message: String,
    /// The graph node it concerns, when it concerns one.
    pub node: Option<String>,
    /// The §4.4 budget sub-label, when the class is budget.
    pub profile: Option<&'static str>,
    /// Always an error today.
    pub severity: Severity,
}

/// A source location in a finding (§5.3 `findings[].locations[]`).
///
/// `text` is a human-only enrichment (the reference's own source line, EXAMPLE 8.1); the
/// `--json` envelope carries only `{file, line}`.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Location {
    /// Repo-root-relative POSIX path.
    pub file: String,
    /// One-based line number.
    pub line: usize,
    /// The line's own source text, human render only.
    pub text: Option<String>,
}

impl AssertionClass {
    /// The wire/flag name of a class (§5.1 `--only`, §5.3 `findings[].class`).
    #[inline]
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Budget => "budget",
            Self::Exhaustiveness => "exhaustiveness",
            Self::Freshness => "freshness",
            Self::Liveness => "liveness",
            Self::Referential => "referential",
            Self::Structural => "structural",
        }
    }

    /// Parse a `--only <class>` value, or `None` when it names no class.
    ///
    /// The caller maps `None` to an exit-2 bad-flag error (§5.3).
    #[inline]
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        ALL_CLASSES.into_iter().find(|class| class.as_str() == name)
    }
}

impl Context<'_> {
    /// Whether `rel` (a repo-root-relative POSIX path) is a VCS-tracked file (§4.1
    /// `enforced_by`: tracked implies committed). Asks git, not [`Self::tracked`]: that is
    /// the `.steleignore`-filtered scan roster, and a referenced guard is not scanned.
    fn tracks(&self, rel: &str) -> Result<bool> {
        let output = git::run(self.root, "ls-files -z --", &[rel])?;
        // An unmerged path is listed once per stage; a failed git lists nothing.
        Ok(output.status.success()
            && output
                .stdout
                .split(|&byte| byte == 0)
                .any(|entry| entry == rel.as_bytes()))
    }
}

impl Finding {
    /// Add a human-only detail line.
    fn detail(mut self, line: impl Into<String>) -> Self {
        self.details.push(line.into());
        self
    }

    /// The display class for the human render (§4.4): `budget[codex]` when a profile
    /// is set, else the bare class name (`referential`, `structural`, …).
    fn display_class(&self) -> String {
        self.profile.map_or_else(
            || self.class.as_str().to_owned(),
            |profile| format!("{}[{profile}]", self.class.as_str()),
        )
    }

    /// An error finding with no details/locations/fix; the builders below add them.
    const fn error(class: AssertionClass, node: Option<String>, message: String) -> Self {
        Self {
            class,
            details: Vec::new(),
            fix: None,
            locations: Vec::new(),
            message,
            node,
            profile: None,
            severity: Severity::Error,
        }
    }

    /// Set the suggested remedy.
    fn fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }

    /// A location; `text` is the reference's own source line (§4.2 structural), printed
    /// after `file:line` in the human render; the JSON envelope still omits it.
    fn location(mut self, file: String, line: usize, text: Option<String>) -> Self {
        self.locations.push(Location { file, line, text });
        self
    }

    /// Tag a finding with its §4.4 budget profile (`codex`/`node`/`claude`).
    const fn profile(mut self, profile: &'static str) -> Self {
        self.profile = Some(profile);
        self
    }

    /// The §5.3 `findings[]` JSON shape.
    ///
    /// `details` stay human-only; `node`/`fix` are `null` when absent. A §4.4 budget
    /// `profile` is folded into `message` as a leading `[codex]` tag (the envelope
    /// schema carries no profile field) so the class stays `budget` yet the profile
    /// remains machine-readable.
    #[inline]
    #[must_use]
    pub fn to_json(&self) -> Value {
        let message = self.profile.map_or_else(
            || self.message.clone(),
            |profile| format!("[{profile}] {}", self.message),
        );
        json!({
            "class": self.class.as_str(),
            "severity": self.severity.as_str(),
            "node": self.node,
            "message": message,
            "fix": self.fix,
            "locations": self.locations
                .iter()
                .map(|loc| json!({ "file": loc.file, "line": loc.line }))
                .collect::<Vec<_>>(),
        })
    }
}

impl Severity {
    /// The wire name of a severity (§5.3 `findings[].severity`).
    const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
        }
    }
}

/// The human render of a finding list (EXAMPLE §8 gallery shape).
///
/// Each finding is a `✗ <class>: <message>` line, then its locations (4-space indent,
/// `file:line`), its detail lines (2-space indent), and its `fix:` line (2-space indent)
/// when set. The trailing `exit 1` in the gallery is the PROCESS exit, not printed text.
#[inline]
#[must_use]
pub fn render_human(findings: &[Finding]) -> String {
    findings
        .iter()
        .map(|finding| {
            let locations = finding
                .locations
                .iter()
                .map(|loc| {
                    loc.text.as_ref().map_or_else(
                        || format!("    {}:{}\n", loc.file, loc.line),
                        |text| format!("    {}:{}  {}\n", loc.file, loc.line, text),
                    )
                })
                .collect::<Vec<_>>()
                .concat();
            let details = finding
                .details
                .iter()
                .map(|detail| format!("  {detail}\n"))
                .collect::<Vec<_>>()
                .concat();
            let fix = finding
                .fix
                .as_ref()
                .map_or_else(String::new, |fix| format!("  fix: {fix}\n"));
            format!(
                "✗ {}: {}\n{locations}{details}{fix}",
                finding.display_class(),
                finding.message
            )
        })
        .collect::<Vec<_>>()
        .concat()
}

/// Run the enabled assertion classes over the rebuilt graph (§4).
///
/// `only` selects exactly one class (§5.1 `--only`); otherwise `config.check.disable`
/// skips classes (§3.4). Findings come back in class order (§4.1–§4.6); the caller maps a
/// non-empty result to exit 1 (§5.3).
#[inline]
pub fn run(ctx: &Context<'_>, only: Option<AssertionClass>) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    for class in ALL_CLASSES {
        let enabled = only.map_or_else(
            || !ctx.config.check.disable.contains(&class),
            |selected| class == selected,
        );
        if enabled {
            findings.extend(match class {
                AssertionClass::Budget => budget::budget(ctx)?,
                AssertionClass::Exhaustiveness => exhaustiveness::exhaustiveness(ctx)?,
                AssertionClass::Freshness => freshness::freshness(ctx)?,
                AssertionClass::Referential => referential::referential(ctx)?,
                AssertionClass::Structural => structural::structural(ctx)?,
                AssertionClass::Liveness => liveness::liveness(ctx)?,
            });
        }
    }
    Ok(findings)
}
