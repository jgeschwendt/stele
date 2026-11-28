//! Lock-file data model and canonical serialization (SPEC §3.2).
//!
//! The lock is the compiled graph, committed to `.stele/graph.lock`; it is the
//! engine's sole read path. Its serialization is a byte-diff contract: `check`
//! byte-compares a fresh in-memory rebuild against the committed file, so the
//! writer here is hand-rolled rather than delegated to a generic pretty-printer.
//! Reading is strict `serde_json` (an unknown `version` is rejected outright,
//! never best-effort parsed); the writer is the canonical serializer.
//!
//! Byte contract (§3.2): UTF-8, LF newlines, exactly one trailing LF, no trailing
//! whitespace, 2-space pretty-print. Object keys are emitted in Unicode-scalar
//! order; `depends`/`decided_by`/`allow` keep authored order while
//! `imports`/`contains`/`claims`/`landmarks` sort by id/slug. Integers only.
//! Strings use minimal escaping — `\" \\ \b \f \n \r \t` plus mandatory C0
//! controls as `\u00xx`; every other character, non-ASCII included, is raw.

use crate::model::{
    Graph, Result, SYSTEM_ID, SteleError, Verified, declaring_dir, node_id, normalize_id,
};
use serde::Deserialize;
use std::collections::BTreeMap;

/// Pretty-print indent width in spaces (§3.2 "2-space pretty-print").
const INDENT_WIDTH: usize = 2;

/// The §5.3 fix line a version-1 lock's input error ends with.
///
/// `migrate` rewrites the sources, `build` then rewrites the lock at version 3.
pub const LEGACY_LOCK_FIX: &str = "run stele migrate, then stele build";

/// The pre-0.3.0 lock version — the `stele:` grammar, which this engine does not
/// parse (§3.2).
pub const LEGACY_LOCK_VERSION: u32 = 1;

/// The only lock format this engine reads or writes (§3.2).
///
/// A committed lock with any other `version` is rejected (exit 2), never best-effort
/// parsed. Version 3 adds each node's declaring `source` file (§2.1 `id:` overrides);
/// version 2 (the glyph notation, §2.5) carries no `source`, so `build` re-locks it;
/// version 1 is the pre-0.3.0 `stele:` grammar, and there is no dual-read — its fix
/// line is [`LEGACY_LOCK_FIX`].
///
/// §4.4 folds the budget tokenizer's identity into this version: lock versions 2 and 3
/// both mean tiktoken-rs@0.12.0 cl100k approximation. A tokenizer swap changes token counts,
/// so it MUST bump this version — the change stays visible and reviewable in the lock.
pub const LOCK_VERSION: u32 = 3;

/// The whole compiled graph.
///
/// `BTreeMap` keys iterate in Unicode-scalar order — which for UTF-8 `String` is byte
/// order, exactly the canonical key order — so `nodes`/`adrs`/`landmarks`/`commands`
/// are pre-sorted by construction.
#[derive(Clone, Debug, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct Lock {
    /// The ADR index, keyed by ADR id.
    #[serde(default)]
    pub adrs: BTreeMap<String, Adr>,
    /// The resolved landmarks, keyed by slug.
    #[serde(default)]
    pub landmarks: BTreeMap<String, Landmark>,
    /// The nodes, keyed by node id.
    #[serde(default)]
    pub nodes: BTreeMap<String, LockNode>,
    /// The lock format version, [`LOCK_VERSION`] for anything this engine writes.
    pub version: u32,
}

/// A compiled ADR entry keyed by its node id in `adrs` (§3.2).
#[derive(Clone, Debug, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct Adr {
    /// The ADR number parsed from the filename.
    pub number: i64,
    /// The ADR file's repo-root-relative path.
    pub path: String,
    /// The lowercased first token of the file's `Status:` line.
    pub status: String,
}

/// A resolved landmark keyed by its slug in `landmarks` (§3.2).
#[derive(Clone, Debug, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct Landmark {
    /// The winning occurrence's repo-root-relative file.
    pub file: String,
    /// The winning occurrence's 1-based line.
    pub line: i64,
    /// The id of the node owning `file`.
    pub node: String,
}

/// A node object — every field present: empty containers `[]`/`{}`, absent scalars
/// `null` (§3.2).
///
/// Field order here is irrelevant; the serializer emits keys in canonical order
/// regardless.
#[derive(Clone, Debug, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct LockNode {
    /// The token budget, when declared.
    pub budget: Option<i64>,
    /// Invariants and hazards together, sorted by claim id.
    pub claims: Vec<LockClaim>,
    /// Named commands the node documents.
    pub commands: BTreeMap<String, String>,
    /// Ids of directly-nested child nodes, sorted.
    pub contains: Vec<String>,
    /// The authored edges.
    pub declared: LockDeclared,
    /// The code-derived truth.
    pub extracted: LockExtracted,
    /// The normalized node id.
    pub id: String,
    /// The lowercase node kind (`component`, `container` or `system`).
    pub kind: String,
    /// The authored one-line purpose, when declared.
    pub purpose: Option<String>,
    /// The declaring AGENTS.md, tree-relative POSIX (`AGENTS.md` for the repo root; in
    /// undercover mode relative to the `.stele/tree` overlay, which emit re-joins) —
    /// the node's file and territory, which an `id:` override (§2.1) decouples from `id`.
    pub source: String,
}

/// Authored edges (§2.2/§2.3): `depends`/`decided_by`/`allow` keep authored order.
#[derive(Clone, Debug, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct LockDeclared {
    /// Tolerated cross-boundary edges, each with its reason.
    pub allow: Vec<LockAllow>,
    /// Decision references (`§ <NNNN>`) the node answers to.
    pub decided_by: Vec<String>,
    /// Declared dependencies on other node ids.
    pub depends: Vec<String>,
}

/// A tolerated cross-boundary edge (§4.2).
#[derive(Clone, Debug, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct LockAllow {
    /// The tolerated `<from> -> <to>` edge.
    pub edge: String,
    /// Why the edge is tolerated.
    pub reason: String,
}

/// Extracted truth (§2.2). `imports` is sorted; Phase C2 derives it from code.
#[derive(Clone, Debug, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct LockExtracted {
    /// The sorted ids the node's code imports.
    pub imports: Vec<String>,
}

/// A claim object with its required `kind` discriminator (§3.2).
///
/// Invariants and hazards round-trip through one `claims[]` array; `id` is the derived
/// slug.
#[derive(Clone, Debug, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct LockClaim {
    /// The authored `anchor:` the claim hangs on.
    pub anchor: String,
    /// The authored `enforced_by:` pointer, when present.
    pub enforced_by: Option<String>,
    /// The derived slug.
    pub id: String,
    /// `invariant` or `hazard`.
    pub kind: String,
    /// `file:line` of the resolved anchor, or `null` when unresolved.
    pub resolved: Option<String>,
    /// The authored `claim:` prose.
    pub text: String,
    /// The freshness watermark, once `build` has stamped it.
    pub verified: Option<LockVerified>,
}

/// Freshness watermark (§4.5), stamped by `build`.
///
/// `digest` is absent for parser-less languages. Carried over verbatim by `check`'s
/// rebuild.
#[derive(Clone, Debug, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct LockVerified {
    /// The AST digest of the claim's enclosing region, when the language has a parser.
    pub digest: Option<String>,
    /// The commit the claim was last verified at.
    pub sha: String,
}

impl From<&Verified> for LockVerified {
    #[inline]
    fn from(verified: &Verified) -> Self {
        Self {
            digest: verified.digest.clone(),
            sha: verified.sha.clone(),
        }
    }
}

impl Lock {
    /// Copy each claim's `verified` watermark from the committed lock into this
    /// freshly-built one, matched by node id + claim id (§4.5 pinned decision).
    ///
    /// `check` rebuilds in-memory for the byte-compare but must NOT re-stamp `verified`
    /// — else any source edit would flip the compare to exit 2 and freshness (exit 1)
    /// could never fire. `build`, the sole stamper, never calls this.
    #[inline]
    pub fn carry_over_verified(&mut self, committed: &Self) {
        for (id, node) in &mut self.nodes {
            let Some(committed_node) = committed.nodes.get(id) else {
                continue;
            };
            for claim in &mut node.claims {
                if let Some(prior) = committed_node
                    .claims
                    .iter()
                    .find(|candidate| candidate.id == claim.id)
                {
                    claim.verified = prior.verified.clone();
                }
            }
        }
    }

    /// Compile the in-memory graph into a lock.
    ///
    /// `landmarks{}` collapses each slug's occurrences to its single winner (§3.2) —
    /// the lexicographically smallest `(file, line)`, with `node` the territory owner of
    /// the winning file (§4.2); duplicates never fail build (so gallery 8.3 keeps build
    /// exit-0). `adrs{}` is the graph's ADR index; each node's `contains` (its
    /// directly-nested children: the territory owner of its declaring directory's
    /// parent, so `apps/web/lib/billing` is contained by `apps/web`, never also by `/`;
    /// directories, not ids, so an `id:` override (§2.1) never moves a node in the tree)
    /// and `extracted.imports` and each claim's `resolved` come straight from the graph.
    /// `verified` is whatever the graph carries — `null` here, since only `build` stamps
    /// it (§4.5) after calling this.
    #[inline]
    #[must_use]
    pub fn from_graph(graph: &Graph) -> Self {
        let territory = graph.territory();
        let contains = {
            let mut contains: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for child in &graph.nodes {
                let dir = declaring_dir(&child.source);
                if dir.is_empty() {
                    continue;
                }
                let parent_dir = dir.rsplit_once('/').map_or("", |(parent, _)| parent);
                if let Some(parent) = territory.owner(parent_dir) {
                    contains
                        .entry(parent.to_owned())
                        .or_default()
                        .push(child.id.clone());
                }
            }
            for children in contains.values_mut() {
                children.sort();
            }
            contains
        };
        Self {
            adrs: graph
                .adrs
                .iter()
                .map(|adr| {
                    (
                        adr.id.clone(),
                        Adr {
                            number: adr.number,
                            path: adr.path.clone(),
                            status: adr.status.clone(),
                        },
                    )
                })
                .collect(),
            landmarks: graph
                .anchors
                .landmarks
                .keys()
                .filter_map(|slug| {
                    graph.anchors.winner(slug).map(|winner| {
                        (
                            slug.clone(),
                            Landmark {
                                file: winner.file.clone(),
                                line: i64::try_from(winner.line).unwrap_or(i64::MAX),
                                node: territory
                                    .owner(&winner.file)
                                    .unwrap_or(SYSTEM_ID)
                                    .to_owned(),
                            },
                        )
                    })
                })
                .collect(),
            nodes: graph
                .nodes
                .iter()
                .map(|node| {
                    let mut claims: Vec<LockClaim> = node
                        .invariants
                        .iter()
                        .chain(&node.hazards)
                        .map(|claim| LockClaim {
                            anchor: claim.anchor.clone(),
                            enforced_by: claim.enforced_by.clone(),
                            id: claim.slug.clone(),
                            kind: claim.kind.as_str().to_owned(),
                            resolved: claim.resolved.clone(),
                            text: claim.text.clone(),
                            verified: claim.verified.as_ref().map(LockVerified::from),
                        })
                        .collect();
                    claims.sort_by(|left, right| left.id.cmp(&right.id));
                    let mut imports = node.extracted_imports.clone();
                    imports.sort();
                    (
                        node.id.clone(),
                        LockNode {
                            budget: node
                                .budget
                                .map(|budget| i64::try_from(budget).unwrap_or(i64::MAX)),
                            claims,
                            commands: node.commands.clone(),
                            contains: contains.get(&node.id).cloned().unwrap_or_default(),
                            declared: LockDeclared {
                                allow: node
                                    .edges
                                    .allow
                                    .iter()
                                    .map(|allow| LockAllow {
                                        edge: allow.edge.clone(),
                                        reason: allow.reason.clone(),
                                    })
                                    .collect(),
                                decided_by: node.edges.decided_by.clone(),
                                depends: node.edges.depends.clone(),
                            },
                            extracted: LockExtracted { imports },
                            id: node.id.clone(),
                            kind: node.kind.as_str().to_owned(),
                            purpose: node.purpose.clone(),
                            source: node.source.to_string_lossy().replace('\\', "/"),
                        },
                    )
                })
                .collect(),
            version: LOCK_VERSION,
        }
    }
}

impl LockNode {
    /// The declaring directory (§4.2): `source`'s parent, `""` for the repo root.
    #[inline]
    #[must_use]
    pub fn dir(&self) -> &str {
        self.source.rsplit_once('/').map_or("", |(dir, _)| dir)
    }
}

/// The `version` alone, read leniently so an unknown-version lock is rejected
/// (exit 2) BEFORE its node shape is validated against this engine's schema
/// (§3.2 "never best-effort parse").
#[derive(Deserialize)]
struct VersionProbe {
    version: u32,
}

/// A minimal JSON tree the canonical writer emits.
///
/// `Object` entries are held in canonical (Unicode-scalar) key order: dynamic maps come
/// from a `BTreeMap` (byte order equals scalar order for UTF-8) and fixed objects are
/// listed alphabetically.
enum Json {
    Array(Vec<Self>),
    Int(i64),
    Null,
    Object(Vec<(String, Self)>),
    Str(String),
}

/// The committed lock's `version`, or an input error (exit 2) if the text is not
/// valid JSON carrying an integer `version`.
#[inline]
pub fn read_version(text: &str) -> Result<u32> {
    let probe: VersionProbe = serde_json::from_str(text)
        .map_err(|error| SteleError::input_msg(format!("malformed lock: {error}")))?;
    Ok(probe.version)
}

/// Strict-parse a committed lock (a stray field is an input error, exit 2).
///
/// The caller checks `version` first via [`read_version`]; this validates the shape,
/// that every node id is a §2.1 id lexeme (emit renders ids raw), and that every
/// `source` is §2.1-normalized and an AGENTS.md — emit joins sources into write paths,
/// so a `..` or absolute one would escape the repo.
#[inline]
pub fn parse_lock(text: &str) -> Result<Lock> {
    let lock: Lock = serde_json::from_str(text)
        .map_err(|error| SteleError::input_msg(format!("malformed lock: {error}")))?;
    match lock.nodes.iter().find(|&(id, node)| {
        node_id(id).as_ref() != Ok(id)
            || normalize_id(&node.source).as_ref() != Ok(&node.source)
            || !(node.source == "AGENTS.md" || node.source.ends_with("/AGENTS.md"))
    }) {
        Some((id, _)) => Err(SteleError::input_msg(format!(
            "malformed lock: node {id:?} id is not an id lexeme, or its source is not a normalized AGENTS.md (§2.1)"
        ))),
        None => Ok(lock),
    }
}

/// Serialize a lock to its canonical bytes (§3.2): 2-space pretty-print, sorted
/// keys, exactly one trailing LF. This is the sole writer of the lock format.
#[inline]
#[must_use]
pub fn to_canonical_string(lock: &Lock) -> String {
    let text = |value: &String| Json::Str(value.clone());
    let opt = |value: Option<&String>| value.map_or(Json::Null, text);
    let strs = |values: &[String]| Json::Array(values.iter().map(text).collect());
    let keyed = |key: &str, value: Json| (key.to_owned(), value);
    let tree = Json::Object(vec![
        keyed(
            "adrs",
            Json::Object(
                lock.adrs
                    .iter()
                    .map(|(id, adr)| {
                        (
                            id.clone(),
                            Json::Object(vec![
                                keyed("number", Json::Int(adr.number)),
                                keyed("path", text(&adr.path)),
                                keyed("status", text(&adr.status)),
                            ]),
                        )
                    })
                    .collect(),
            ),
        ),
        keyed(
            "landmarks",
            Json::Object(
                lock.landmarks
                    .iter()
                    .map(|(slug, landmark)| {
                        (
                            slug.clone(),
                            Json::Object(vec![
                                keyed("file", text(&landmark.file)),
                                keyed("line", Json::Int(landmark.line)),
                                keyed("node", text(&landmark.node)),
                            ]),
                        )
                    })
                    .collect(),
            ),
        ),
        keyed(
            "nodes",
            Json::Object(
                lock.nodes
                    .iter()
                    .map(|(id, node)| {
                        (
                            id.clone(),
                            Json::Object(vec![
                                keyed("budget", node.budget.map_or(Json::Null, Json::Int)),
                                keyed(
                                    "claims",
                                    Json::Array(
                                        node.claims
                                            .iter()
                                            .map(|claim| {
                                                Json::Object(vec![
                                                    keyed("anchor", text(&claim.anchor)),
                                                    keyed(
                                                        "enforced_by",
                                                        opt(claim.enforced_by.as_ref()),
                                                    ),
                                                    keyed("id", text(&claim.id)),
                                                    keyed("kind", text(&claim.kind)),
                                                    keyed("resolved", opt(claim.resolved.as_ref())),
                                                    keyed("text", text(&claim.text)),
                                                    keyed(
                                                        "verified",
                                                        claim.verified.as_ref().map_or(
                                                            Json::Null,
                                                            |verified| {
                                                                Json::Object(vec![
                                                                    keyed(
                                                                        "digest",
                                                                        opt(verified
                                                                            .digest
                                                                            .as_ref()),
                                                                    ),
                                                                    keyed(
                                                                        "sha",
                                                                        text(&verified.sha),
                                                                    ),
                                                                ])
                                                            },
                                                        ),
                                                    ),
                                                ])
                                            })
                                            .collect(),
                                    ),
                                ),
                                keyed(
                                    "commands",
                                    Json::Object(
                                        node.commands
                                            .iter()
                                            .map(|(name, command)| (name.clone(), text(command)))
                                            .collect(),
                                    ),
                                ),
                                keyed("contains", strs(&node.contains)),
                                keyed(
                                    "declared",
                                    Json::Object(vec![
                                        keyed(
                                            "allow",
                                            Json::Array(
                                                node.declared
                                                    .allow
                                                    .iter()
                                                    .map(|allow| {
                                                        Json::Object(vec![
                                                            keyed("edge", text(&allow.edge)),
                                                            keyed("reason", text(&allow.reason)),
                                                        ])
                                                    })
                                                    .collect(),
                                            ),
                                        ),
                                        keyed("decided_by", strs(&node.declared.decided_by)),
                                        keyed("depends", strs(&node.declared.depends)),
                                    ]),
                                ),
                                keyed(
                                    "extracted",
                                    Json::Object(vec![keyed(
                                        "imports",
                                        strs(&node.extracted.imports),
                                    )]),
                                ),
                                keyed("id", text(&node.id)),
                                keyed("kind", text(&node.kind)),
                                keyed("purpose", opt(node.purpose.as_ref())),
                                keyed("source", text(&node.source)),
                            ]),
                        )
                    })
                    .collect(),
            ),
        ),
        keyed("version", Json::Int(i64::from(lock.version))),
    ]);
    let mut out = String::new();
    write_json(&mut out, tree, 0);
    out.push('\n');
    out
}

/// Emit `value` at nesting `depth`: scalars inline, containers one entry per line.
fn write_json(out: &mut String, value: Json, depth: usize) {
    let indent = |buffer: &mut String, level: usize| {
        buffer.push_str(&" ".repeat(level.saturating_mul(INDENT_WIDTH)));
    };
    let (open, close, items) = match value {
        Json::Array(items) => (
            '[',
            ']',
            items
                .into_iter()
                .map(|item| (None, item))
                .collect::<Vec<_>>(),
        ),
        Json::Int(number) => {
            out.push_str(&number.to_string());
            return;
        }
        Json::Null => {
            out.push_str("null");
            return;
        }
        Json::Object(entries) => (
            '{',
            '}',
            entries
                .into_iter()
                .map(|(key, item)| (Some(key), item))
                .collect(),
        ),
        Json::Str(text) => {
            write_string(out, &text);
            return;
        }
    };
    let filled = !items.is_empty();
    out.push(open);
    for (index, (key, item)) in items.into_iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push('\n');
        indent(out, depth.saturating_add(1));
        if let Some(name) = key {
            write_string(out, &name);
            out.push_str(": ");
        }
        write_json(out, item, depth.saturating_add(1));
    }
    if filled {
        out.push('\n');
        indent(out, depth);
    }
    out.push(close);
}

/// Emit a JSON string with §3.2 minimal escaping: the named escapes, C0 controls
/// as lowercase `\u00xx`, everything else (non-ASCII included) raw.
fn write_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if control < ' ' => {
                out.extend(format!("\\u{:04x}", u32::from(control)).chars());
            }
            other => out.push(other),
        }
    }
    out.push('"');
}
