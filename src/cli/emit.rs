//! `stele emit` (§3.1/§6.1): render the committed lock into generated regions, the
//! transpose indexes, harness shims and `.claude/rules/` (§3.3), or diff them under `--check`.

use super::{
    CommandOutput, Mode, RUN_BUILD_HINT, TREE_DIR, Workspace,
    fs::{ensure_info_exclude, in_tree_target, write_atomic, write_under_root},
    read_committed_lock, read_if_present, require_lock_version,
};
use crate::config;
use crate::emit;
use crate::lock::{self, Lock, LockNode};
use crate::model::{ExitCode, Result, SYSTEM_ID, SteleError};
use crate::parse;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{read, read_dir, read_to_string, remove_file, write};
use std::path::{Path, PathBuf};

/// The `emit --check` flag (§3.1): render to memory and diff against on-disk regions
/// and index files, failing CI on divergence instead of rewriting.
pub(super) const EMIT_CHECK_FLAG: &str = "--check";
/// The `emit --claude-rules` flag (§3.3): additionally render path-scoped
/// `.claude/rules/*.md` from node claims (opt-in).
pub(super) const EMIT_CLAUDE_RULES_FLAG: &str = "--claude-rules";
/// The transpose-index directory (§6.1), relative to the repo root.
pub(super) const INDEX_DIR: &str = ".stele/index";
pub(super) const INVARIANTS_INDEX: &str = "invariants.md";
pub(super) const HAZARDS_INDEX: &str = "hazards.md";
/// The `.claude/rules/` directory (§3.3), relative to the repo root.
const CLAUDE_RULES_DIR: &str = ".claude/rules";
/// The CLAUDE.md shim (§3.3): one line pointing Claude Code at the sibling AGENTS.md.
/// Written at the graph home AND beside every nested node's AGENTS.md — Claude Code has no
/// native AGENTS.md discovery at any level (verified empirically 2026-09-16, 2.1.273), but a
/// nested `CLAUDE.md` is lazily loaded on the first read under its directory, and its
/// `@AGENTS.md` import pulls the sibling node file with it.
const CLAUDE_SHIM: &str = "CLAUDE.md";
const CLAUDE_SHIM_CONTENT: &str = "@AGENTS.md\n";
/// The undercover shim (§3.5): the single materialized file, at the invoking work-tree
/// root, a relative `@`-import of the overlay root node. `CLAUDE.local.md` is auto-loaded
/// alongside `CLAUDE.md` and docs-recommended gitignored (verified 2026-07-21) — the private
/// analogue of the §3.3 `@AGENTS.md` line.
const CLAUDE_LOCAL_SHIM: &str = "CLAUDE.local.md";

/// `stele emit` (§5.1): read the COMMITTED lock (never rebuild, §3.2/§5.1) and render
/// every node's generated region in place — only between its markers — plus the
/// transpose indexes (§6.1) and the CLAUDE.md shim (§3.3). `--check` diffs instead of
/// writing (divergence → exit 1, §3.1); `--claude-rules` additionally renders
/// path-scoped `.claude/rules/*.md` (§3.3, opt-in). Like `node`/`blame` it trusts the
/// committed lock and does not byte-compare — staleness is `check`'s job (§5.3).
#[expect(
    clippy::single_call_fn,
    reason = "verb entry dispatched once from the command table"
)]
pub(super) fn emit(ws: &Workspace, args: &[&str]) -> Result<CommandOutput> {
    let _config = config::load(&ws.home)?;
    let on_disk = read_committed_lock(&ws.home)?;
    require_lock_version(&on_disk)?;
    let lock = lock::parse_lock(&on_disk)?;

    if ws.mode == Mode::Undercover {
        // Self-heal (§3.5): re-ensure the `info/exclude` block before rendering, so the shim and
        // overlay this emit (re)writes never surface in `git status`. No-op when unchanged.
        ensure_info_exclude(&ws.common)?;
    }

    // `--claude-rules` is a normal-mode-only projection (§3.5): undercover materializes exactly
    // ONE file, the `CLAUDE.local.md` shim, so the multi-file `.claude/rules/*.md` fan-out has
    // no home here — reject it as an input error (exit 2) rather than silently scaffolding a
    // second surface. Checked before the `--check` dispatch so the flag is rejected regardless.
    if ws.mode == Mode::Undercover && args.contains(&EMIT_CLAUDE_RULES_FLAG) {
        return Err(SteleError::input_msg(
            "--claude-rules is unavailable in undercover mode; the single materialized file is \
             CLAUDE.local.md",
        ));
    }

    // All emit targets live at the graph home (§3.5): node regions, the transpose indexes,
    // the shim, and any `.claude/rules/*.md` all render under `home`.
    let claude_rules = args.contains(&EMIT_CLAUDE_RULES_FLAG);
    if args.contains(&EMIT_CHECK_FLAG) {
        return emit_check(ws, &lock, claude_rules);
    }
    emit_write(ws, &lock, claude_rules)
}

/// Render every region in place, write both transpose indexes, ensure the CLAUDE.md
/// shim, and (when `claude_rules`) render `.claude/rules/*.md`. `emit` rewrites strictly
/// between markers and under `.stele/`/`.claude/` — never the marker lines or authored
/// prose (§5.1).
#[expect(
    clippy::single_call_fn,
    reason = "the write mode of emit, taken whenever `--check` is absent"
)]
fn emit_write(ws: &Workspace, lock: &Lock, claude_rules: bool) -> Result<CommandOutput> {
    let root = &ws.home;
    // An id collision or a hand-authored target in the rules projection is an input error
    // before the first write.
    let rules = claude_rules
        .then(|| render_claude_rules(lock))
        .transpose()?;
    for name in rules.iter().flat_map(BTreeMap::keys) {
        // guard one generated `.claude/rules/<name>` (§3.3) before the first write: a target that
        // exists and does NOT open with [`emit::CLAUDE_RULE_MARKER`] is a foreign file, refused
        // with an exit-2 input error naming it (never overwrite a team's rule); an absent or
        // marker-carrying target may be (re)generated. Bytes, not text: a non-UTF-8 rule is
        // foreign, never mistaken for an absent one.
        if let Ok(existing) = read(root.join(CLAUDE_RULES_DIR).join(name))
            && !existing.starts_with(emit::CLAUDE_RULE_MARKER.as_bytes())
        {
            return Err(SteleError::input(
                format!("{CLAUDE_RULES_DIR}/{name}"),
                1,
                "refusing to overwrite a hand-authored .claude/rules file (no stele marker line); \
                 move it aside or delete it, then re-run stele emit --claude-rules",
            ));
        }
    }
    // Every region renders and validates before the first write: no half-written tree.
    let mut writes = Vec::new();
    for node in lock.nodes.values() {
        let path = node_agents_path(ws, node);
        let contents = read_node_agents(root, &path)?;
        let region = require_region(&path, &contents)?;
        let rendered = emit::render_region(lock, node);
        let head = contents.get(..region.content_start).unwrap_or_default();
        // the LF that terminates the begin marker's line before `emit` fills a region for the
        // first time (§3.1/§7): the one-line empty form `<!-- @stele --><!-- @end -->` that
        // `init` scaffolds owns no bytes and no newline, so filling it with non-empty content
        // must close the marker line, or the first `emit` would render a form no later `emit`
        // reproduces and `emit --check` would diverge forever; empty content (a childless
        // component's region) leaves the one-line form byte-identical
        let lead = if rendered.is_empty() || head.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        let updated = format!(
            "{head}{lead}{rendered}{}",
            contents.get(region.content_end..).unwrap_or_default()
        );
        if updated != contents {
            let target = in_tree_target(root, &path).ok_or_else(|| {
                SteleError::input(
                    &path,
                    1,
                    "node AGENTS.md links outside the work tree; refusing to write through it",
                )
            })?;
            writes.push((root.join(target), updated));
        }
    }
    for entry in &writes {
        write_atomic(&entry.0, &entry.1, None)?;
    }

    for (name, content) in indexes(lock) {
        write_under_root(root, INDEX_DIR, name, &content)?;
    }
    // ensure the harness shims exist when the graph declares a system node (§3.3/§3.5),
    // mode-aware. Normal: `CLAUDE.md` = `@AGENTS.md` at the graph home AND one beside every
    // nested node's AGENTS.md — Claude Code loads no AGENTS.md natively at any level, so
    // without the nested shim a node file is invisible (verified empirically 2026-09-16,
    // 2.1.273). Undercover: `CLAUDE.local.md` at the invoking WORK-tree root, a single relative
    // `@`-import of the overlay root node (§3.5) — exactly one materialized file, so no nested
    // shims (nothing is ever written under `.stele/tree/`). All are only-if-absent — an existing
    // shim is the operator's (or team's) and is never overwritten, even when it differs; a
    // symlink there, even dangling, counts as existing, so a repo-planted link never steers the
    // write outside the tree. Ensure-on-write only: `emit --check` does NOT diff any shim (a
    // shim is not a generated region).
    if lock.nodes.contains_key(SYSTEM_ID) {
        match ws.mode {
            Mode::Normal => {
                let path = ws.home.join(CLAUDE_SHIM);
                if path.symlink_metadata().is_err() {
                    write(&path, CLAUDE_SHIM_CONTENT).map_err(|err| {
                        SteleError::internal(format!("write {CLAUDE_SHIM}: {err}"))
                    })?;
                }
                // the root node's shim is the one just written, so the only-if-absent guard
                // skips it
                for node in lock.nodes.values() {
                    let nested = ws.home.join(&node.source).with_file_name(CLAUDE_SHIM);
                    if nested.symlink_metadata().is_ok() {
                        continue;
                    }
                    write(&nested, CLAUDE_SHIM_CONTENT).map_err(|err| {
                        SteleError::internal(format!("write {}: {err}", nested.display()))
                    })?;
                }
            }
            Mode::Undercover => {
                // The shim belongs at the invoking work-tree root (`ws.work`, §3.5), where the
                // root-anchored `/CLAUDE.local.md` exclude entry matches.
                let path = ws.work.join(CLAUDE_LOCAL_SHIM);
                if path.symlink_metadata().is_err() {
                    // the relative path from the canonicalized work-tree root to the overlay root
                    // node file `<home>/.stele/tree/AGENTS.md`, for the shim's `@`-import: both
                    // roots canonicalized (§3.5), the common prefix stripped, one `..` per
                    // remaining work component, then the remaining home components and the
                    // overlay tail
                    let canon_work = ws.work.canonicalize().unwrap_or_else(|_| ws.work.clone());
                    let canon_home = ws.home.canonicalize().unwrap_or_else(|_| ws.home.clone());
                    let work_comps: Vec<_> = canon_work.components().collect();
                    let home_comps: Vec<_> = canon_home.components().collect();
                    let common = work_comps
                        .iter()
                        .zip(&home_comps)
                        .take_while(|pair| pair.0 == pair.1)
                        .count();
                    let mut import = PathBuf::new();
                    for _ in common..work_comps.len() {
                        import.push("..");
                    }
                    for comp in home_comps.iter().skip(common) {
                        import.push(comp.as_os_str());
                    }
                    import.push(TREE_DIR);
                    import.push("AGENTS.md");
                    write(
                        &path,
                        format!("@{}\n", import.to_string_lossy().replace('\\', "/")),
                    )
                    .map_err(|err| {
                        SteleError::internal(format!("write {CLAUDE_LOCAL_SHIM}: {err}"))
                    })?;
                }
            }
        }
    }
    if let Some(rules) = rules {
        // Prune first: on a case-folding filesystem a write keeps an existing entry's case, so
        // after a case-only rename (`Billing` → `billing`) a later prune of `Billing.md` would
        // delete the rule just written. Each write is gated on the stele marker (above): a
        // foreign file is NEVER clobbered nor pruned.
        for name in stale_claude_rules(root, &rules) {
            remove_file(root.join(CLAUDE_RULES_DIR).join(&name)).map_err(|err| {
                SteleError::internal(format!("remove {CLAUDE_RULES_DIR}/{name}: {err}"))
            })?;
        }
        for (name, entry) in &rules {
            write_under_root(root, CLAUDE_RULES_DIR, name, &entry.1)?;
        }
    }

    let regions = lock.nodes.len();
    Ok(CommandOutput::new(
        json!({ "regions": regions, "indexes": 2 }),
        Some(format!(
            "stele emit: rendered {regions} region(s) and 2 index file(s)"
        )),
    ))
}

/// The two transpose indexes (§6.1) as `(file name under INDEX_DIR, rendered content)`.
fn indexes(lock: &Lock) -> [(&'static str, String); 2] {
    [
        (INVARIANTS_INDEX, emit::render_invariants_index(lock)),
        (HAZARDS_INDEX, emit::render_hazards_index(lock)),
    ]
}

/// Render to memory and byte-diff against on-disk regions and index files (§3.1) — and,
/// when `claude_rules`, the `.claude/rules/*.md` projection, a stale marker-stamped file
/// included; any divergence is an assertion failure (exit 1) naming each divergent file.
/// Missing regions and malformed markers remain input errors (exit 2), same as `emit`.
#[expect(
    clippy::single_call_fn,
    reason = "the check mode of emit, taken only on `--check`"
)]
fn emit_check(ws: &Workspace, lock: &Lock, claude_rules: bool) -> Result<CommandOutput> {
    let root = &ws.home;
    let mut divergent: Vec<String> = Vec::new();
    for node in lock.nodes.values() {
        let path = node_agents_path(ws, node);
        let contents = read_node_agents(root, &path)?;
        let region = require_region(&path, &contents)?;
        if contents.get(region.content_start..region.content_end)
            != Some(emit::render_region(lock, node).as_str())
        {
            divergent.push(path.display().to_string());
        }
    }
    for (name, content) in indexes(lock) {
        check_file(root, INDEX_DIR, name, &content, &mut divergent);
    }
    if claude_rules {
        let rules = render_claude_rules(lock)?;
        for (name, entry) in &rules {
            check_file(root, CLAUDE_RULES_DIR, name, &entry.1, &mut divergent);
        }
        divergent.extend(
            stale_claude_rules(root, &rules)
                .iter()
                .map(|name| format!("{CLAUDE_RULES_DIR}/{name}")),
        );
    }

    if divergent.is_empty() {
        return Ok(CommandOutput::new(
            json!({ "checked": lock.nodes.len() }),
            Some("stele emit --check: every generated region and index is up to date".to_owned()),
        ));
    }
    Err(SteleError {
        exit: ExitCode::Assertion,
        file: None,
        line: None,
        message: format!(
            "emit --check: {} generated file(s) diverge from the graph; run stele emit:\n{}",
            divergent.len(),
            divergent.join("\n")
        ),
    })
}

/// A node's AGENTS.md path — the lock's recorded `source` (never derived from the id, which
/// an `id:` override decouples, §2.1), mode-aware (§3.5). Normal mode returns the
/// home-relative source path (`emit` joins it onto `ws.home == "."`). Undercover mode
/// returns the absolute overlay path `<home>/.stele/tree/<source>`; `emit`'s later
/// `ws.home`-join is a no-op on an absolute path.
fn node_agents_path(ws: &Workspace, node: &LockNode) -> PathBuf {
    match ws.mode {
        Mode::Normal => PathBuf::from(&node.source),
        Mode::Undercover => ws.home.join(TREE_DIR).join(&node.source),
    }
}

/// Read a node's AGENTS.md: a file gone since the build is a stale lock (exit 2), any
/// other IO failure exit 3.
fn read_node_agents(root: &Path, path: &Path) -> Result<String> {
    read_if_present(&root.join(path), &path.display())?.ok_or_else(|| {
        SteleError::input_msg(format!(
            "lock names {} but it is gone; {RUN_BUILD_HINT}",
            path.display()
        ))
    })
}

/// Locate a node's generated region, mapping its absence to the §3.1 exit-2 error that
/// points the user at `stele init` (`emit` never scaffolds the region itself).
fn require_region(path: &Path, contents: &str) -> Result<parse::Region> {
    parse::find_region(path, contents)?.ok_or_else(|| {
        SteleError::input(
            path,
            1,
            "node AGENTS.md has no generated region (`<!-- @stele -->` … `<!-- @end -->`); \
             run stele init to scaffold it (§3.1)",
        )
    })
}

/// The `.claude/rules/` projection (§3.3): filename → (node id, content) for every node that
/// declares claims. [`emit::rule_slug`] flattens `/`, so two ids can share a filename (`a/b`
/// and `a-b`; `root` and the system node), and a case-folding filesystem (APFS, NTFS) makes
/// `A-b` and `a-b` one file too — an exit-2 input error naming both, never a silent
/// overwrite.
fn render_claude_rules(lock: &Lock) -> Result<BTreeMap<String, (&str, String)>> {
    let mut rules: BTreeMap<String, (&str, String)> = BTreeMap::new();
    for (id, node) in lock.nodes.iter().filter(|entry| !entry.1.claims.is_empty()) {
        let name = format!("{}.md", emit::rule_slug(id));
        let rule = (id.as_str(), emit::render_claude_rule(id, node));
        let folded = name.to_lowercase();
        if let Some(other) = rules
            .iter()
            .find_map(|entry| (entry.0.to_lowercase() == folded).then_some(entry.1.0))
        {
            return Err(SteleError::input_msg(format!(
                "node ids `{other}` and `{id}` both map to {CLAUDE_RULES_DIR}/{name}; rename one"
            )));
        }
        rules.extend([(name, rule)]);
    }
    Ok(rules)
}

/// The marker-stamped `.claude/rules/` files (sorted) the projection no longer renders —
/// a node removed or left claim-free. Foreign files are never stale.
fn stale_claude_rules(root: &Path, rules: &BTreeMap<String, (&str, String)>) -> BTreeSet<String> {
    let dir = root.join(CLAUDE_RULES_DIR);
    read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| {
            !rules.contains_key(name)
                && read_to_string(dir.join(name))
                    .is_ok_and(|text| text.starts_with(emit::CLAUDE_RULE_MARKER))
        })
        .collect()
}

/// Byte-diff one on-disk generated file against its freshly-rendered content; a missing or
/// divergent file is recorded for the `emit --check` failure list.
fn check_file(root: &Path, dir: &str, name: &str, expected: &str, divergent: &mut Vec<String>) {
    let path = root.join(dir).join(name);
    if read_to_string(&path).ok().as_deref() != Some(expected) {
        divergent.push(format!("{dir}/{name}"));
    }
}
