//! The read/query surface (§5.1, §5.3): every verb here reads the COMMITTED lock and never
//! rebuilds — a missing lock is exit 2 "run stele build", freshness is trusted (staleness is
//! `check`'s job). None writes anything.

use super::{
    CommandOutput, Workspace,
    emit::{HAZARDS_INDEX, INDEX_DIR, INVARIANTS_INDEX},
    load_committed, rebase_on_cwd,
};
use crate::emit;
use crate::lock::{Lock, LockClaim, LockNode};
use crate::model::{Result, SYSTEM_ID, SteleError, dir_contains, normalize_id};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;

/// The default `unfold` radius (§5.1): the node plus its one-hop neighbours.
const DEFAULT_UNFOLD_DEPTH: u32 = 1;

/// A claim table row for the transpose queries: the owning node, the claim slug, its
/// prose, and its anchor.
struct ClaimRow {
    anchor: String,
    node: String,
    slug: String,
    text: String,
}

/// `stele root` (§6): the initialContext as text — the six items in order. Items 1–2
/// (identity, commands) render from the system node here; items 3–6 (hazards, router,
/// indexes, engine) reuse the `emit` region renderer so `root` and the materialized
/// root AGENTS.md never diverge.
#[expect(
    clippy::single_call_fn,
    reason = "verb entry dispatched once from the command table"
)]
pub(super) fn cmd_root(ws: &Workspace, _: &[&str]) -> Result<CommandOutput> {
    let lock = load_committed(&ws.home)?;
    let system = lock.nodes.get(SYSTEM_ID).ok_or_else(|| {
        SteleError::input_msg("the repo root declares no `kind: system` node; nothing to render")
    })?;
    // the `--json` `data`: the six items as structured fields
    let router: Vec<Value> = neighbours(system)
        .iter()
        .filter_map(|id| lock.nodes.get(id))
        .map(|node| json!({ "id": node.id, "kind": node.kind, "purpose": node.purpose }))
        .collect();
    let hazards = collect_claims(&lock, "hazard", None);
    let data = json!({
        "purpose": system.purpose,
        "commands": system.commands,
        "hazards": hazards.iter().map(|hazard| json!({
            "node": hazard.node, "claim": hazard.slug, "text": hazard.text, "anchor": hazard.anchor,
        })).collect::<Vec<_>>(),
        "router": router,
        "indexes": [
            format!("{INDEX_DIR}/{INVARIANTS_INDEX}"),
            format!("{INDEX_DIR}/{HAZARDS_INDEX}"),
        ],
    });
    // items 1–2 as text: the identity line, then the §6 item 2 command table (not
    // oracle-pinned): a compact `| command | run |` markdown table, or a `(none)` note when the
    // node declares none
    let mut text = format!(
        "{}\n\n## Commands\n\n",
        emit::flat(system.purpose.as_deref().unwrap_or(""))
    );
    if system.commands.is_empty() {
        text.push_str("(none)\n");
    } else {
        text.push_str("| command | run |\n| --- | --- |\n");
        text.extend(
            system
                .commands
                .iter()
                .map(|(name, cmd)| format!("| {} | {} |\n", emit::cell(name), emit::cell(cmd))),
        );
    }
    // Items 3–6 reuse the shared `emit` renderer (leading `\n`, no trailing newline).
    text.push_str(&emit::render_region(&lock, system));
    text.push('\n');
    Ok(CommandOutput::new(data, Some(text)))
}

/// `stele node <id>` (§5.1): one node, all fields, human-readable. Accepts an
/// abbreviated id when it names exactly one node (§2.4); an unknown id is exit 2
/// listing near-miss candidates.
#[expect(
    clippy::single_call_fn,
    reason = "verb entry dispatched once from the command table"
)]
pub(super) fn node(ws: &Workspace, args: &[&str]) -> Result<CommandOutput> {
    let Some(query) = args.get(1) else {
        return Err(SteleError::input_msg("usage: stele node <id>"));
    };
    let lock = load_committed(&ws.home)?;
    let node = resolve_node(&lock, query)?;
    Ok(CommandOutput::new(node_json(node), Some(render_node(node))))
}

/// `stele unfold <id> [--depth N]` (§5.1): the full node, then its neighbours out to
/// `depth` hops as `id · kind · purpose` summaries. A neighbour is a child (`contains`)
/// or a `depends` target; depth 2 expands each neighbour's neighbours in turn.
#[expect(
    clippy::single_call_fn,
    reason = "verb entry dispatched once from the command table"
)]
pub(super) fn unfold(ws: &Workspace, args: &[&str]) -> Result<CommandOutput> {
    // The id follows a leading `--depth N` (dispatch held argv to that grammar).
    let Some(query) = args.get(if args.get(1) == Some(&"--depth") {
        3
    } else {
        1
    }) else {
        return Err(SteleError::input_msg(
            "usage: stele unfold <id> [--depth N]",
        ));
    };
    // `--depth N` (§5.1): a positive integer, defaulting to [`DEFAULT_UNFOLD_DEPTH`]; a
    // non-integer or zero is an exit-2 error
    let depth = match flag_value(args, "--depth")? {
        None => DEFAULT_UNFOLD_DEPTH,
        Some(value) => match value.parse::<u32>() {
            Ok(parsed) if parsed >= 1 => parsed,
            _ => {
                return Err(SteleError::input_msg(format!(
                    "--depth expects a positive integer, got {value:?}"
                )));
            }
        },
    };
    let lock = load_committed(&ws.home)?;
    let node = resolve_node(&lock, query)?;
    // BFS out to `depth` hops, collecting `(hop-distance, node)` for each node reachable
    // through the neighbour relation, nearest first, each node once
    let mut seen: BTreeSet<String> = BTreeSet::from([node.id.clone()]);
    let mut frontier = vec![node];
    let mut hops = Vec::new();
    for distance in 1..=depth {
        if frontier.is_empty() {
            break;
        }
        let mut next = Vec::new();
        for current in frontier {
            for id in neighbours(current) {
                if seen.insert(id.clone())
                    && let Some(neighbour) = lock.nodes.get(&id)
                {
                    hops.push((distance, neighbour));
                    next.push(neighbour);
                }
            }
        }
        frontier = next;
    }
    // the human render: the full node, then a hop list indented by distance
    let mut lines = vec![
        render_node(node),
        format!("\nneighbours (depth {depth}):\n"),
    ];
    if hops.is_empty() {
        lines.push("  (none)\n".to_owned());
    }
    lines.extend(hops.iter().map(|hop| {
        format!(
            "{}{} · {} · {}\n",
            "  ".repeat(usize::try_from(hop.0).unwrap_or_default()),
            hop.1.id,
            hop.1.kind,
            emit::flat(hop.1.purpose.as_deref().unwrap_or(""))
        )
    }));
    Ok(CommandOutput::new(
        json!({
            "node": node_json(node),
            "depth": depth,
            "hops": hops.iter().map(|hop| json!({
                "depth": hop.0,
                "id": hop.1.id,
                "kind": hop.1.kind,
                "purpose": hop.1.purpose,
            })).collect::<Vec<_>>(),
        }),
        Some(lines.concat()),
    ))
}

/// `stele invariants [--touching <path>]` (§5.1): every invariant claim repo-wide, or
/// — with `--touching` — the claims of the node owning `<path>` PLUS all its ancestors.
/// Invariant EXPOSURE surfaces upward (a root invariant reaches every descendant), the
/// §4.2 contrast to structural permission, which never inherits.
#[expect(
    clippy::single_call_fn,
    reason = "verb entry dispatched once from the command table"
)]
pub(super) fn invariants(ws: &Workspace, args: &[&str]) -> Result<CommandOutput> {
    let lock = load_committed(&ws.home)?;
    let scope = flag_value(args, "--touching")?
        .map(|raw| -> Result<Vec<String>> {
            // `raw` relative to the work-tree top level, lexically (§3.5): an absolute path is
            // folded, then stripped of its shortest ancestor that canonicalizes to the top
            // level — so a symlinked spelling of the tree (macOS `/var` → `/private/var`) lands
            // inside it while an in-tree symlink scopes by its own location, never its target.
            // A relative path is already folded top-level-relative (`run` rebased it on the
            // cwd). One escaping the tree is exit 2.
            let relative = if Path::new(raw).is_relative() {
                (!Path::new(raw).starts_with("..")).then(|| raw.to_owned())
            } else {
                let (folded, root) = (
                    Path::new("/").join(rebase_on_cwd("", raw)),
                    ws.work.canonicalize().ok(),
                );
                let top = folded
                    .ancestors()
                    .filter(|ancestor| ancestor.canonicalize().ok() == root)
                    .last();
                top.and_then(|top| Some(folded.strip_prefix(top).ok()?.to_string_lossy().into()))
            };
            let path = relative.ok_or_else(|| {
                SteleError::input_msg(format!("--touching {raw:?} is outside the work tree"))
            })?;
            // the node ids whose invariants a `--touching <path>` query surfaces (§4.2 upward
            // exposure): the node whose declaring directory (its lock `source`'s parent, never
            // its id) is the deepest to enclose `path`, plus every node enclosing that one (the
            // repo root included); empty when no node owns the path
            let path = normalize_id(&path).unwrap_or(path);
            let path = if path == SYSTEM_ID { "" } else { &path };
            let Some(owner) = lock
                .nodes
                .values()
                .filter(|node| dir_contains(node.dir(), path))
                .max_by_key(|node| node.dir().len())
            else {
                return Ok(Vec::new());
            };
            Ok(lock
                .nodes
                .values()
                .filter(|node| dir_contains(node.dir(), owner.dir()))
                .map(|node| node.id.clone())
                .collect())
        })
        .transpose()?;
    let rows = collect_claims(&lock, "invariant", scope.as_deref());
    Ok(CommandOutput::new(
        claims_data(&rows),
        Some(render_claim_rows("invariants", &rows)),
    ))
}

/// `stele hazards [--node <id>]` (§5.1): every active hazard repo-wide, or just the
/// hazards declared by `<id>` (abbreviations accepted). No upward exposure — a hazard
/// is reported by the node that owns it.
#[expect(
    clippy::single_call_fn,
    reason = "verb entry dispatched once from the command table"
)]
pub(super) fn hazards(ws: &Workspace, args: &[&str]) -> Result<CommandOutput> {
    let lock = load_committed(&ws.home)?;
    let scope: Option<Vec<String>> = match flag_value(args, "--node")? {
        Some(query) => Some(vec![resolve_node(&lock, query)?.id.clone()]),
        None => None,
    };
    let rows = collect_claims(&lock, "hazard", scope.as_deref());
    Ok(CommandOutput::new(
        claims_data(&rows),
        Some(render_claim_rows("hazards", &rows)),
    ))
}

/// `stele nodes [--kind <kind>]` (§5.1): every node as `id · kind · purpose`, optionally
/// filtered to a single kind.
#[expect(
    clippy::single_call_fn,
    reason = "verb entry dispatched once from the command table"
)]
pub(super) fn nodes(ws: &Workspace, args: &[&str]) -> Result<CommandOutput> {
    let lock = load_committed(&ws.home)?;
    let kind = flag_value(args, "--kind")?;
    // A typo is a §5.3 bad flag, never an empty listing; the auxiliary kinds (§2.1) are
    // valid and list no authored node.
    let kinds = ["adr", "anchor", "component", "container", "system"];
    if let Some(unknown) = kind.filter(|name| !kinds.contains(name)) {
        return Err(SteleError::input_msg(format!(
            "unknown --kind {unknown:?}; expected one of {}",
            kinds.join("|")
        )));
    }
    let rows: Vec<&LockNode> = lock
        .nodes
        .values()
        .filter(|node| kind.is_none_or(|want| node.kind == want))
        .collect();
    let data = json!({
        "nodes": rows.iter().map(|node| json!({
            "id": node.id, "kind": node.kind, "purpose": node.purpose,
        })).collect::<Vec<_>>(),
    });
    let text = rows
        .iter()
        .map(|node| {
            format!(
                "{} · {} · {}\n",
                node.id,
                node.kind,
                emit::flat(node.purpose.as_deref().unwrap_or(""))
            )
        })
        .collect::<Vec<_>>()
        .concat();
    Ok(CommandOutput::new(data, Some(text)))
}

// ─── query rendering + resolution helpers ────────────────────────────────────

/// Resolve a node query to its lock node (§2.4): an exact id (including the system root's
/// `/` and `.` forms and the empty id) wins; else the query must abbreviate exactly one
/// node by final path segment. Ambiguous or unknown queries are exit-2 errors, the
/// unknown case listing near-miss candidates.
fn resolve_node<'lock>(lock: &'lock Lock, query: &str) -> Result<&'lock LockNode> {
    let canonical = normalize_id(query).unwrap_or_else(|_| query.to_owned());
    // Lock ids are normalized (§3.2 strict parse) and normalization is idempotent, so a raw
    // query that is itself a lock id always normalizes to that id.
    if let Some(node) = lock.nodes.get(&canonical) {
        return Ok(node);
    }
    // the final path segment of a node id (§2.4 abbreviation); the system id `/` is its own
    // segment
    let abbrev: Vec<&LockNode> = lock
        .nodes
        .values()
        .filter(|node| {
            (if node.id == SYSTEM_ID {
                node.id.as_str()
            } else {
                node.id.rsplit('/').next().unwrap_or(&node.id)
            }) == query
        })
        .collect();
    match abbrev.as_slice() {
        &[only] => return Ok(only),
        &[] => {}
        many => {
            return Err(SteleError::input_msg(format!(
                "node {query:?} is ambiguous — it abbreviates {}",
                many.iter()
                    .map(|node| node.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    }
    let near: Vec<&str> = lock
        .nodes
        .keys()
        .filter(|id| id.contains(query))
        .map(String::as_str)
        .collect();
    let candidates = if near.is_empty() {
        lock.nodes.keys().map(String::as_str).collect::<Vec<_>>()
    } else {
        near
    };
    Err(SteleError::input_msg(format!(
        "no node {query:?}; candidates: {}",
        candidates.join(", ")
    )))
}

/// The value following `name` in `args`, or `None` when the flag is absent. A flag
/// present with no following value is an exit-2 error.
fn flag_value<'args>(args: &'args [&str], name: &str) -> Result<Option<&'args str>> {
    args.iter()
        .position(|arg| *arg == name)
        .map_or(Ok(None), |index| {
            args.get(index.saturating_add(1))
                .copied()
                .map(Some)
                .ok_or_else(|| SteleError::input_msg(format!("{name} requires a value")))
        })
}

/// A node's one-hop neighbours (§5.1 unfold): its child nodes (`contains`) and its
/// `depends` targets, id-sorted and de-duplicated.
fn neighbours(node: &LockNode) -> Vec<String> {
    let mut ids: Vec<String> = node.contains.clone();
    ids.extend(node.declared.depends.clone());
    ids.sort();
    ids.dedup();
    ids
}

/// Collect claims of one kind (`invariant`/`hazard`) across the lock, optionally
/// restricted to the node ids in `scope`. Ordered by node id then slug.
fn collect_claims(lock: &Lock, kind: &str, scope: Option<&[String]>) -> Vec<ClaimRow> {
    let mut rows = Vec::new();
    for (id, node) in &lock.nodes {
        if scope.is_some_and(|ids| !ids.iter().any(|candidate| candidate == id)) {
            continue;
        }
        for claim in &node.claims {
            if claim.kind == kind {
                rows.push(ClaimRow {
                    anchor: claim.anchor.clone(),
                    node: id.clone(),
                    slug: claim.id.clone(),
                    text: claim.text.clone(),
                });
            }
        }
    }
    rows.sort_by(|left, right| (&left.node, &left.slug).cmp(&(&right.node, &right.slug)));
    rows
}

/// The `--json` `data` for a claim query: the rows as `{node, claim, text, anchor}`.
fn claims_data(rows: &[ClaimRow]) -> Value {
    json!({
        "claims": rows.iter().map(|row| json!({
            "node": row.node, "claim": row.slug, "text": row.text, "anchor": row.anchor,
        })).collect::<Vec<_>>(),
    })
}

/// The human render of a claim query: one line per row, `node · claim → anchor`.
fn render_claim_rows(title: &str, rows: &[ClaimRow]) -> String {
    let mut out = format!("{title} ({}):\n", rows.len());
    if rows.is_empty() {
        out.push_str("  (none)\n");
    }
    out.extend(rows.iter().map(|row| {
        format!(
            "  {} · {} — {} (→ {})\n",
            row.node,
            row.slug,
            emit::flat(&row.text),
            row.anchor
        )
    }));
    out
}

/// The human render of one node (`stele node`): kind header, then every populated
/// field — purpose, commands, edges, claims, containment, extracted imports, budget.
fn render_node(node: &LockNode) -> String {
    let mut lines = vec![format!("{} ({})\n", node.id, node.kind)];
    if let Some(purpose) = node.purpose.as_ref() {
        lines.push(format!("purpose: {}\n", emit::flat(purpose)));
    }
    if !node.commands.is_empty() {
        lines.push("commands:\n".to_owned());
        lines.extend(
            node.commands
                .iter()
                .map(|(name, cmd)| format!("  {name}: {cmd}\n")),
        );
    }
    lines.push(format!(
        "depends: {}\n",
        if node.declared.depends.is_empty() {
            "(none)".to_owned()
        } else {
            node.declared.depends.join(", ")
        }
    ));
    if !node.declared.decided_by.is_empty() {
        lines.push(format!(
            "decided_by: {}\n",
            node.declared.decided_by.join(", ")
        ));
    }
    lines.extend(
        node.declared
            .allow
            .iter()
            .map(|allow| format!("allow: {} — {}\n", allow.edge, emit::flat(&allow.reason))),
    );
    render_claim_group(&mut lines, node, "invariant", "invariants");
    render_claim_group(&mut lines, node, "hazard", "hazards");
    if !node.contains.is_empty() {
        lines.push(format!("contains: {}\n", node.contains.join(", ")));
    }
    if !node.extracted.imports.is_empty() {
        lines.push(format!("imports: {}\n", node.extracted.imports.join(", ")));
    }
    if let Some(budget) = node.budget {
        lines.push(format!("budget: {budget}\n"));
    }
    lines.concat()
}

/// Append a node's claims of one kind to the human render, each as
/// `- [slug] text (anchor → resolved)`.
fn render_claim_group(lines: &mut Vec<String>, node: &LockNode, kind: &str, heading: &str) {
    let group: Vec<&LockClaim> = node
        .claims
        .iter()
        .filter(|claim| claim.kind == kind)
        .collect();
    if group.is_empty() {
        return;
    }
    lines.push(format!("{heading}:\n"));
    lines.extend(group.into_iter().map(|claim| {
        let resolved = claim
            .resolved
            .as_deref()
            .map_or_default(|shown| format!(" → {shown}"));
        format!(
            "  - [{}] {} ({}{})\n",
            claim.id,
            emit::flat(&claim.text),
            claim.anchor,
            resolved
        )
    }));
}

/// The `--json` `data` for `stele node`: every field of the lock node.
fn node_json(node: &LockNode) -> Value {
    json!({
        "id": node.id,
        "kind": node.kind,
        "purpose": node.purpose,
        "budget": node.budget,
        "commands": node.commands,
        "depends": node.declared.depends,
        "decided_by": node.declared.decided_by,
        "allow": node.declared.allow.iter().map(|allow| json!({
            "edge": allow.edge, "reason": allow.reason,
        })).collect::<Vec<_>>(),
        "contains": node.contains,
        "imports": node.extracted.imports,
        "invariants": claims_json(node, "invariant"),
        "hazards": claims_json(node, "hazard"),
    })
}

/// A node's claims of one kind as JSON objects (`stele node` / `unfold` payload).
fn claims_json(node: &LockNode, kind: &str) -> Vec<Value> {
    node.claims
        .iter()
        .filter(|claim| claim.kind == kind)
        .map(|claim| {
            json!({
                "claim": claim.id,
                "text": claim.text,
                "anchor": claim.anchor,
                "enforced_by": claim.enforced_by,
                "resolved": claim.resolved,
            })
        })
        .collect()
}
