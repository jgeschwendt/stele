//! `.steleignore` — gitignore-syntax scan exclusion (SPEC §2.4).
//!
//! A committed root `.steleignore` hides paths from ALL build/check source scanning:
//! node discovery (§3.1), the anchor scan (§2.4), import extraction (§4.2), AND the
//! §4.3 exhaustiveness directory walk. Every one of those consumes the same tracked-
//! file list, so filtering that single list at its source (`tracked_files`, cli/graph.rs) is
//! the whole integration: an ignored subtree contributes no files, hence no nodes, no
//! anchors, no imports, and — the reading the task pins down — no directory the
//! exhaustiveness scan can call a recall failure. An ignored dir is INVISIBLE, not
//! unmapped; "invisible to all scanning" is exactly why it cannot fire §4.3.
//!
//! `.steleignore` is a SOURCE input to `build` (§2.4), never check-time config (§3.4):
//! it feeds the tracked-file list every `build` reads, so the lock is
//! `.steleignore`-dependent by construction and `.stele/config.toml` stays graph-free.
//!
//! Syntax is a faithful subset of gitignore(5): blank and `#` lines are skipped; `!`
//! negates (last matching pattern wins); a leading or internal `/` anchors the pattern
//! to the repo root; a trailing `/` matches directories only; `*` and `?` match within
//! one path segment; `**` matches across segments; a slash-free pattern matches at any
//! depth; as in git, nothing re-includes a file under an excluded directory. One documented
//! divergence from full gitignore, unreachable by a source-scan exclude list: character
//! classes (`[a-z]`) and backslash escapes are not parsed.

use crate::model::{Result, SteleError};
use std::fs::read;
use std::io::ErrorKind;
use std::path::Path;

/// The committed root exclude file (§2.4).
const STELEIGNORE_FILE: &str = ".steleignore";

/// The spanning segment: a whole-segment `**`.
const DOUBLE_STAR: &str = "**";

/// The compiled root `.steleignore`: an ordered pattern list matched last-wins.
#[derive(Debug, Default)]
pub struct Steleignore {
    patterns: Vec<Pattern>,
}

/// One compiled ignore pattern. `segments` is the `/`-split glob (a leading `**` is
/// synthesized for a slash-free pattern so it matches at any depth); `dir_only` marks a
/// trailing-slash pattern that matches directories only; `negated` marks a `!` pattern.
#[derive(Debug)]
struct Pattern {
    dir_only: bool,
    negated: bool,
    segments: Vec<String>,
}

impl Steleignore {
    /// Whether a repo-root-relative POSIX `path` is excluded (§2.4), judged as git walks:
    /// each ancestor directory, then the file, by its last matching pattern (`!`
    /// re-includes; a trailing-`/` pattern judges directories only). An excluded ancestor
    /// excludes everything under it, past any later `!`.
    #[inline]
    #[must_use]
    pub fn is_ignored(&self, path: &str) -> bool {
        let segments: Vec<&str> = path.split('/').filter(|seg| !seg.is_empty()).collect();
        (1..=segments.len())
            .filter_map(|len| segments.get(..len))
            .any(|prefix| {
                let file = prefix.len() == segments.len();
                (self.patterns.iter().rev())
                    .find(|pat| !(file && pat.dir_only) && seg_match(&pat.segments, prefix))
                    .is_some_and(|pat| !pat.negated)
            })
    }

    /// Load the root `.steleignore` (§2.4). Absent → an empty matcher (ignore nothing),
    /// which is why a repo without one behaves exactly as before this feature.
    #[inline]
    pub fn load(root: &Path) -> Result<Self> {
        match read(root.join(STELEIGNORE_FILE)) {
            Ok(bytes) => Ok(Self::parse(&String::from_utf8_lossy(&bytes))),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(SteleError::internal(format!(
                "read {STELEIGNORE_FILE}: {err}"
            ))),
        }
    }

    /// Compile every non-comment line into a [`Pattern`] (§2.4 gitignore subset); a
    /// leading BOM is skipped, as git skips it.
    #[inline]
    pub fn parse(contents: &str) -> Self {
        Self {
            patterns: contents
                .trim_start_matches('\u{feff}')
                .lines()
                .filter_map(Pattern::parse)
                .collect(),
        }
    }
}

impl Pattern {
    /// Compile one `.steleignore` line, or `None` for a blank/comment line.
    #[expect(
        clippy::single_call_fn,
        reason = "the filter_map callback in Steleignore::parse, not a once-per-run step"
    )]
    fn parse(raw: &str) -> Option<Self> {
        // A CRLF file leaves a trailing CR; trailing spaces are insignificant in the
        // gitignore subset we support (escaped trailing spaces are not modeled).
        let line = raw.strip_suffix('\r').unwrap_or(raw).trim_end();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }

        let (negated, line) = line
            .strip_prefix('!')
            .map_or((false, line), |rest| (true, rest));
        let (dir_only, line) = line
            .strip_suffix('/')
            .map_or((false, line), |rest| (true, rest));

        // Any remaining `/` (leading or internal) anchors the pattern to the repo root;
        // a slash-free pattern matches at any depth, expressed as a leading `**`. A pattern
        // with no segment left (`/`, `!`) matches nothing, as in git.
        let mut segments: Vec<String> = line
            .split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect();
        if segments.is_empty() {
            return None;
        }
        if !line.contains('/') {
            segments.insert(0, DOUBLE_STAR.to_owned());
        }
        Some(Self {
            dir_only,
            negated,
            segments,
        })
    }
}

/// Match a pattern's segment list against a candidate segment list, `**` spanning zero
/// or more segments — one or more when trailing, so `dir/**` matches inside `dir`, never
/// `dir` itself. A full (both-exhausted) match is required.
fn seg_match(pattern: &[String], candidate: &[&str]) -> bool {
    pattern
        .split_first()
        .map_or(candidate.is_empty(), |(glob, rest)| {
            if glob == DOUBLE_STAR {
                (usize::from(rest.is_empty())..=candidate.len()).any(|skip| {
                    candidate
                        .get(skip..)
                        .is_some_and(|tail| seg_match(rest, tail))
                })
            } else {
                candidate
                    .split_first()
                    .is_some_and(|(head, tail)| glob_match(glob, head) && seg_match(rest, tail))
            }
        })
}

/// Match a single-segment glob (`*` any run, `?` one char, else literal) against `text`.
/// Iterative wildcard matching with `*`-backtracking; `/` never appears in a segment.
#[expect(
    clippy::single_call_fn,
    reason = "runs per segment inside the recursive matcher, not a once-per-run step"
)]
fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut pat_at, mut text_at) = (0usize, 0usize);
    let (mut star, mut resume) = (None, 0usize);
    while let Some(&text_char) = text.get(text_at) {
        let pat_char = pattern.get(pat_at).copied();
        if pat_char == Some('?') || pat_char == Some(text_char) {
            pat_at = pat_at.saturating_add(1);
            text_at = text_at.saturating_add(1);
        } else if pat_char == Some('*') {
            star = Some(pat_at);
            resume = text_at;
            pat_at = pat_at.saturating_add(1);
        } else if let Some(star_at) = star {
            pat_at = star_at.saturating_add(1);
            resume = resume.saturating_add(1);
            text_at = resume;
        } else {
            return false;
        }
    }
    while pattern.get(pat_at) == Some(&'*') {
        pat_at = pat_at.saturating_add(1);
    }
    pat_at == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config, model::ExitCode};
    use std::fs::create_dir_all;

    fn ig(patterns: &str, path: &str) -> bool {
        Steleignore::parse(patterns).is_ignored(path)
    }

    #[test]
    fn dir_pattern_excludes_the_whole_subtree() {
        let rules = "tests/fixtures/\n";
        assert!(ig(rules, "tests/fixtures/acme/AGENTS.md"));
        assert!(ig(rules, "tests/fixtures/acme/apps/web/refund.ex"));
        // The directory itself and sibling files stay visible.
        assert!(!ig(rules, "tests/cli.rs"));
        assert!(!ig(rules, "tests/fixtures.md"));
    }

    #[test]
    fn blank_and_comment_lines_are_skipped() {
        let rules = "# a comment\n\n  \ntests/fixtures/\n";
        assert!(ig(rules, "tests/fixtures/x"));
        // A pattern with no segment left (`/`, `//`, a bare `!`) matches nothing, as in git.
        assert_eq!(
            Steleignore::parse("# only comments\n\n/\n//\n!\n")
                .patterns
                .len(),
            0
        );
    }

    #[test]
    fn an_unreadable_input_file_is_an_internal_error() {
        // A directory where `.steleignore` or `.stele/config.toml` belongs: exit 3, not a skip.
        let dir = tempfile::tempdir().unwrap();
        create_dir_all(dir.path().join(".stele/config.toml")).unwrap();
        create_dir_all(dir.path().join(STELEIGNORE_FILE)).unwrap();
        let internal = Some(ExitCode::Internal);
        assert_eq!(
            Steleignore::load(dir.path()).err().map(|err| err.exit),
            internal
        );
        assert_eq!(config::load(dir.path()).err().map(|err| err.exit), internal);
    }

    #[test]
    fn slash_free_pattern_matches_at_any_depth() {
        let rules = "node_modules\n";
        assert!(ig(rules, "node_modules/pkg/index.js"));
        assert!(ig(rules, "apps/web/node_modules/pkg/index.js"));
        assert!(!ig(rules, "apps/web/src/node_modules_helper.rs"));
    }

    #[test]
    fn anchored_pattern_binds_to_the_root() {
        let rules = "/target\n";
        assert!(ig(rules, "target/debug/stele"));
        // A deeper `target` is untouched by the root-anchored pattern.
        assert!(!ig(rules, "crates/inner/target/x"));
    }

    #[test]
    fn glob_and_doublestar() {
        assert!(ig("*.tmp\n", "a/b/c.tmp"));
        assert!(!ig("*.tmp\n", "a/b/c.tmpx"));
        assert!(ig("c.tmp**\n", "a/b/c.tmp"));
        assert!(ig("build/**/gen.rs\n", "build/a/b/gen.rs"));
        assert!(ig("build/**/gen.rs\n", "build/gen.rs"));
        assert!(!ig("build/**/gen.rs\n", "build/a/gen.rsx"));
    }

    #[test]
    fn negation_reincludes_last_wins() {
        let rules = "*.log\n!keep.log\n";
        assert!(ig(rules, "a/debug.log"));
        assert!(!ig(rules, "a/keep.log"));
    }

    #[test]
    fn negation_follows_git_directory_by_directory() {
        // A dir-only `!` never re-includes a file a file pattern excluded.
        assert!(ig("*_gen.py\n!lib/\n", "lib/vendor/copy_gen.py"));
        // Nothing re-includes a file under an excluded directory…
        assert!(ig("vendor/\n!vendor/keep.py\n", "vendor/keep.py"));
        // …but re-including the directory itself does, and `dir/**` excludes only its contents.
        assert!(!ig("build/\n!build/\n", "build/x"));
        assert!(!ig("vendor/**\n!vendor/keep.py\n", "vendor/keep.py"));
        assert!(ig("vendor/**\n!vendor/keep.py\n", "vendor/drop.py"));
    }
}
