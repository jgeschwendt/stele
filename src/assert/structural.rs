//! Structural (§4.2): extracted cross-node imports against declared `depends`, both
//! directions, minus the `.stele/freeze.json` baseline `check --freeze` writes.

use super::{Context, Finding};
use crate::config::AssertionClass;
use crate::model::{Node, Result, SteleError};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;

/// The committed structural baseline, relative to the repo root (§4.2 `--freeze`).
const FREEZE_PATH: &str = ".stele/freeze.json";
/// The freeze-file format version this engine reads and writes.
const FREEZE_VERSION: u32 = 1;

/// The two structural directions (§4.2).
///
/// The string form is the `direction` key in `.stele/freeze.json` and the discriminator
/// in a [`FreezeKey`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Direction {
    /// A declared `depends` edge with no extracted import backing it (reverse).
    Vestigial,
    /// An extracted cross-node import with no covering `depends` (forward).
    Violation,
}

/// `.stele/freeze.json` as read: an array of `{direction, node, target}` entries.
#[derive(Deserialize)]
struct FreezeFile {
    /// The baselined violations; absent reads as none.
    #[serde(default)]
    violations: Vec<FreezeKey>,
}

/// One structural violation's identity (§4.2 freeze key `{node, direction, target}`).
///
/// Also a `.stele/freeze.json` entry. Field order is the canonical baseline sort (node,
/// then direction, then target); the file's key order is the JSON map's (alphabetical).
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "field order is the derived Ord: node, direction, target is the canonical baseline sort"
)]
struct FreezeKey {
    /// The node whose edge is violated.
    node: String,
    /// `vestigial` or `violation`, per [`Direction::as_str`].
    direction: String,
    /// The edge's far end.
    target: String,
}

/// A current structural violation: its stable [`FreezeKey`] (for baselining) plus the
/// [`Finding`] it renders to.
struct StructuralViolation {
    /// What the human and JSON renders show.
    finding: Finding,
    /// Its identity for baselining.
    key: FreezeKey,
}

impl Direction {
    /// The `direction` string in a freeze entry.
    const fn as_str(self) -> &'static str {
        match self {
            Self::Vestigial => "vestigial",
            Self::Violation => "violation",
        }
    }
}

/// The structural class (§4.2): every current violation in both directions.
///
/// Minus the ones baselined in `.stele/freeze.json` (a NEW violation still surfaces; a
/// baselined one that no longer occurs is simply unused). An absent file is an empty
/// baseline; malformed content is an input error (exit 2); a genuine IO failure is
/// internal (exit 3).
#[expect(
    clippy::single_call_fn,
    reason = "the class entry the dispatcher in mod.rs calls"
)]
pub(super) fn structural(ctx: &Context<'_>) -> Result<Vec<Finding>> {
    let baseline: BTreeSet<FreezeKey> = match fs::read_to_string(ctx.home.join(FREEZE_PATH)) {
        Ok(text) => serde_json::from_str::<FreezeFile>(&text)
            .map_err(|err| SteleError::input_msg(format!("malformed {FREEZE_PATH}: {err}")))?
            .violations
            .into_iter()
            .collect(),
        Err(err) if err.kind() == ErrorKind::NotFound => BTreeSet::new(),
        Err(err) => return Err(SteleError::internal(format!("read {FREEZE_PATH}: {err}"))),
    };
    Ok(structural_violations(ctx)
        .into_iter()
        .filter(|violation| !baseline.contains(&violation.key))
        .map(|violation| violation.finding)
        .collect())
}

/// The freeze identity of one violation.
fn freeze_key(node: &Node, direction: Direction, target: &str) -> FreezeKey {
    FreezeKey {
        node: node.id.clone(),
        direction: direction.as_str().to_owned(),
        target: target.to_owned(),
    }
}

/// Every CURRENT structural violation (§4.2), both directions, before any freeze
/// filtering — the set `--freeze` baselines and `check` filters against. A node with
/// empty `depends` is airtight (any cross-node import violates); an `allow` entry
/// suppresses BOTH directions for its edge.
fn structural_violations(ctx: &Context<'_>) -> Vec<StructuralViolation> {
    let mut violations = Vec::new();
    for node in &ctx.graph.nodes {
        let allowed: BTreeSet<&str> = node
            .edges
            .allow
            .iter()
            .map(|allow| allow.edge.as_str())
            .collect();
        let declared: BTreeSet<&str> = node.edges.depends.iter().map(String::as_str).collect();

        // Forward (violation): an extracted cross-node import covered by neither a
        // declared depends edge nor an allow entry. EXAMPLE 8.1: `<node> imports <target>
        // — edge not declared`, located at every contributing reference occurrence, with
        // the node's declared depends and the remove/declare/allow fix.
        for target in &node.extracted_imports {
            if declared.contains(target.as_str()) || allowed.contains(target.as_str()) {
                continue;
            }
            let mut finding = Finding::error(
                AssertionClass::Structural,
                Some(node.id.clone()),
                format!("{} imports {target} — edge not declared", node.id),
            );
            for occ in ctx
                .graph
                .import_edges
                .get(&(node.id.clone(), target.to_owned()))
                .into_iter()
                .flatten()
            {
                finding = finding.location(occ.file.clone(), occ.line, Some(occ.text.clone()));
            }
            violations.push(StructuralViolation {
                key: freeze_key(node, Direction::Violation, target),
                finding: finding
                    .detail(format!(
                        "declared depends of {}: [{}]",
                        node.id,
                        node.edges.depends.join(", ")
                    ))
                    .fix(format!(
                        "remove the import, or declare it in {} (and mean it), or \
                         allow: {{edge: {target}, reason: \"...\"}} for dynamic/DI cases",
                        node.source.display()
                    )),
            });
        }

        // Reverse (vestigial): a declared depends edge with no extracted import backing
        // it and no allow entry. EXAMPLE 8.2: `<node> declares depends on <target> — no
        // import found`, with the doc-lied detail and the remove/allow fix.
        for target in &node.edges.depends {
            if node.extracted_imports.iter().any(|import| import == target)
                || allowed.contains(target.as_str())
            {
                continue;
            }
            violations.push(StructuralViolation {
                key: freeze_key(node, Direction::Vestigial, target),
                finding: Finding::error(
                    AssertionClass::Structural,
                    Some(node.id.clone()),
                    format!("{} declares depends on {target} — no import found", node.id),
                )
                .detail(
                    "the signature promises a dependency the code no longer has \
                     (doc lied, or dependency died)",
                )
                .fix(format!(
                    "remove the edge from {}, or allow: with reason if the dep is runtime-dynamic",
                    node.source.display()
                )),
            });
        }
    }
    violations
}

/// `stele check --freeze` (§4.2): baseline every CURRENT structural violation (both
/// directions) into `.stele/freeze.json`, canonically sorted with a trailing LF, and
/// return the count. Every later `check` suppresses exactly these; new violations
/// still fail.
#[expect(
    clippy::single_call_fn,
    reason = "the `check --freeze` entry gate.rs calls"
)]
pub fn write_freeze(ctx: &Context<'_>) -> Result<usize> {
    let keys: BTreeSet<FreezeKey> = structural_violations(ctx)
        .into_iter()
        .map(|violation| violation.key)
        .collect();
    // The canonical bytes (§4.2): 2-space pretty-print, keys in Unicode-scalar order (the
    // `Value` map is a BTreeMap), one trailing LF — a byte-stable, committed-friendly file.
    // `.stele/` exists: `check` has just read the lock from it.
    let canonical = json!({ "version": FREEZE_VERSION, "violations": keys });
    fs::write(ctx.home.join(FREEZE_PATH), format!("{canonical:#}\n"))
        .map_err(|err| SteleError::internal(format!("write {FREEZE_PATH}: {err}")))?;
    Ok(keys.len())
}
