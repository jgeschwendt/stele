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
    AdrEntry, AnchorData, Claim, Graph, Node, Result, SteleError, Territory, Verified,
    declaring_dir, node_id, normalize_id,
};
use serde::Deserialize;
use std::collections::BTreeMap;

/// The only lock format this engine reads or writes (§3.2). A committed lock with
/// any other `version` is rejected (exit 2), never best-effort parsed. Version 3 adds
/// each node's declaring `source` file (§2.1 `id:` overrides); version 2 (the glyph
/// notation, §2.5) carries no `source`, so `build` re-locks it; version 1 is the pre-0.3.0
/// `stele:` grammar, and there is no dual-read — its fix line is [`LEGACY_LOCK_FIX`].
///
/// §4.4 folds the budget tokenizer's identity into this version: lock versions 2 and 3
/// both mean tiktoken-rs@0.12.0 cl100k approximation. A tokenizer swap changes token counts,
/// so it MUST bump this version — the change stays visible and reviewable in the lock.
pub const LOCK_VERSION: u32 = 3;

/// The pre-0.3.0 lock version — the `stele:` grammar, which this engine does not
/// parse (§3.2).
pub const LEGACY_LOCK_VERSION: u32 = 1;

/// The §5.3 fix line a version-1 lock's input error ends with: `migrate` rewrites the
/// sources, `build` then rewrites the lock at version 3.
pub const LEGACY_LOCK_FIX: &str = "run stele migrate, then stele build";

/// Pretty-print indent width in spaces (§3.2 "2-space pretty-print").
const INDENT_WIDTH: usize = 2;

// ─── the lock data model (§3.2) ──────────────────────────────────────────────

/// The whole compiled graph. `BTreeMap` keys iterate in Unicode-scalar order —
/// which for UTF-8 `String` is byte order, exactly the canonical key order — so
/// `nodes`/`adrs`/`landmarks`/`commands` are pre-sorted by construction.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lock {
    #[serde(default)]
    pub adrs: BTreeMap<String, Adr>,
    #[serde(default)]
    pub landmarks: BTreeMap<String, Landmark>,
    #[serde(default)]
    pub nodes: BTreeMap<String, LockNode>,
    pub version: u32,
}

/// A compiled ADR entry keyed by its node id in `adrs` (§3.2).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Adr {
    pub number: i64,
    pub path: String,
    pub status: String,
}

/// A resolved landmark keyed by its slug in `landmarks` (§3.2).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Landmark {
    pub file: String,
    pub line: i64,
    pub node: String,
}

/// A node object — every field present: empty containers `[]`/`{}`, absent
/// scalars `null` (§3.2). Field order here is irrelevant; the serializer emits
/// keys in canonical order regardless.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockNode {
    pub budget: Option<i64>,
    pub claims: Vec<LockClaim>,
    pub commands: BTreeMap<String, String>,
    pub contains: Vec<String>,
    pub declared: LockDeclared,
    pub extracted: LockExtracted,
    pub id: String,
    pub kind: String,
    pub purpose: Option<String>,
    /// The declaring AGENTS.md, tree-relative POSIX (`AGENTS.md` for the repo root; in
    /// undercover mode relative to the `.stele/tree` overlay, which emit re-joins) —
    /// the node's file and territory, which an `id:` override (§2.1) decouples from `id`.
    pub source: String,
}

impl LockNode {
    /// The declaring directory (§4.2): `source`'s parent, `""` for the repo root.
    #[must_use]
    pub fn dir(&self) -> &str {
        self.source.rsplit_once('/').map_or("", |(dir, _)| dir)
    }
}

/// Authored edges (§2.2/§2.3): `depends`/`decided_by`/`allow` keep authored order.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockDeclared {
    pub allow: Vec<LockAllow>,
    pub decided_by: Vec<String>,
    pub depends: Vec<String>,
}

/// A tolerated cross-boundary edge (§4.2).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockAllow {
    pub edge: String,
    pub reason: String,
}

/// Extracted truth (§2.2). `imports` is sorted; Phase C2 derives it from code.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockExtracted {
    pub imports: Vec<String>,
}

/// A claim object with its required `kind` discriminator (§3.2) so invariants and
/// hazards round-trip through one `claims[]` array. `id` is the derived slug.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockClaim {
    pub anchor: String,
    pub enforced_by: Option<String>,
    pub id: String,
    pub kind: String,
    pub resolved: Option<String>,
    pub text: String,
    pub verified: Option<LockVerified>,
}

/// Freshness watermark (§4.5), stamped by `build`. `digest` is absent for
/// parser-less languages. Carried over verbatim by `check`'s rebuild.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockVerified {
    pub digest: Option<String>,
    pub sha: String,
}

impl From<&Verified> for LockVerified {
    fn from(verified: &Verified) -> Self {
        Self {
            digest: verified.digest.clone(),
            sha: verified.sha.clone(),
        }
    }
}

// ─── building the lock from the in-memory graph (§5.1 pipeline) ───────────────

impl Lock {
    /// Compile the in-memory graph into a lock. `landmarks{}` collapses each slug's
    /// occurrences to its single winner (§3.2); `adrs{}` is the graph's ADR index;
    /// each node's `contains`/`extracted.imports` and each claim's `resolved` come
    /// straight from the graph. `verified` is whatever the graph carries — `null`
    /// here, since only `build` stamps it (§4.5) after calling this.
    #[must_use]
    pub fn from_graph(graph: &Graph) -> Self {
        let territory = graph.territory();
        let contains = compute_contains(&graph.nodes, &territory);
        let mut nodes = BTreeMap::new();
        for node in &graph.nodes {
            let node_contains = contains.get(&node.id).cloned().unwrap_or_default();
            nodes.insert(node.id.clone(), LockNode::from_node(node, node_contains));
        }
        Self {
            adrs: build_adrs(&graph.adrs),
            landmarks: build_landmarks(&graph.anchors, &territory),
            nodes,
            version: LOCK_VERSION,
        }
    }

    /// Copy each claim's `verified` watermark from the committed lock into this
    /// freshly-built one, matched by node id + claim id (§4.5 pinned decision).
    /// `check` rebuilds in-memory for the byte-compare but must NOT re-stamp
    /// `verified` — else any source edit would flip the compare to exit 2 and
    /// freshness (exit 1) could never fire. `build`, the sole stamper, never
    /// calls this.
    pub fn carry_over_verified(&mut self, committed: &Self) {
        for (id, node) in &mut self.nodes {
            let Some(committed_node) = committed.nodes.get(id) else {
                continue;
            };
            for claim in &mut node.claims {
                if let Some(prior) = committed_node.claims.iter().find(|c| c.id == claim.id) {
                    claim.verified = prior.verified.clone();
                }
            }
        }
    }
}

impl LockNode {
    fn from_node(node: &Node, contains: Vec<String>) -> Self {
        let mut claims: Vec<LockClaim> = node
            .invariants
            .iter()
            .chain(node.hazards.iter())
            .map(LockClaim::from_claim)
            .collect();
        claims.sort_by(|a, b| a.id.cmp(&b.id));

        let mut imports = node.extracted_imports.clone();
        imports.sort();

        Self {
            budget: node.budget.map(|b| i64::try_from(b).unwrap_or(i64::MAX)),
            claims,
            commands: node.commands.clone(),
            contains,
            declared: LockDeclared {
                allow: node
                    .edges
                    .allow
                    .iter()
                    .map(|a| LockAllow {
                        edge: a.edge.clone(),
                        reason: a.reason.clone(),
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
        }
    }
}

impl LockClaim {
    fn from_claim(claim: &Claim) -> Self {
        Self {
            anchor: claim.anchor.clone(),
            enforced_by: claim.enforced_by.clone(),
            id: claim.slug.clone(),
            kind: claim.kind.as_str().to_owned(),
            resolved: claim.resolved.clone(),
            text: claim.text.clone(),
            verified: claim.verified.as_ref().map(LockVerified::from),
        }
    }
}

/// The containment tree (§3.2 `contains[]`): each node's directly-nested child
/// node ids, sorted. A node's parent is the territory owner (§4.2) of its declaring
/// directory's parent — the DEEPEST other node whose directory encloses it — so
/// `apps/web/lib/billing` is contained by `apps/web`, never also by `/`. Directories,
/// not ids: an `id:` override (§2.1) never moves a node in the tree.
fn compute_contains(nodes: &[Node], territory: &Territory) -> BTreeMap<String, Vec<String>> {
    let mut contains: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for child in nodes {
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
}

/// The lock's `landmarks{}` (§3.2): each slug's single winner — the
/// lexicographically smallest `(file, line)` — keyed by slug, with `node` the
/// territory owner of the winning file (§4.2). Duplicate occurrences never fail
/// build; they collapse to the winner here (so gallery 8.3 keeps build exit-0).
fn build_landmarks(anchors: &AnchorData, territory: &Territory) -> BTreeMap<String, Landmark> {
    let mut landmarks = BTreeMap::new();
    for slug in anchors.landmarks.keys() {
        if let Some(winner) = anchors.winner(slug) {
            let node = territory
                .owner(&winner.file)
                .unwrap_or(crate::model::SYSTEM_ID);
            landmarks.insert(
                slug.clone(),
                Landmark {
                    file: winner.file.clone(),
                    line: winner.line as i64,
                    node: node.to_owned(),
                },
            );
        }
    }
    landmarks
}

/// The lock's `adrs{}` (§3.2), keyed by ADR id; `BTreeMap` sorts by id (§3.2).
fn build_adrs(adrs: &[AdrEntry]) -> BTreeMap<String, Adr> {
    adrs.iter()
        .map(|a| {
            (
                a.id.clone(),
                Adr {
                    number: a.number,
                    path: a.path.clone(),
                    status: a.status.clone(),
                },
            )
        })
        .collect()
}

// ─── reading (strict `serde_json`) ────────────────────────────────────────────

/// The `version` alone, read leniently so an unknown-version lock is rejected
/// (exit 2) BEFORE its node shape is validated against this engine's schema
/// (§3.2 "never best-effort parse").
#[derive(Deserialize)]
struct VersionProbe {
    version: u32,
}

/// The committed lock's `version`, or an input error (exit 2) if the text is not
/// valid JSON carrying an integer `version`.
pub fn read_version(text: &str) -> Result<u32> {
    let probe: VersionProbe = serde_json::from_str(text)
        .map_err(|e| SteleError::input_msg(format!("malformed lock: {e}")))?;
    Ok(probe.version)
}

/// Strict-parse a committed lock (a stray field is an input error, exit 2). The
/// caller checks `version` first via [`read_version`]; this validates the shape, that
/// every node id is a §2.1 id lexeme (emit renders ids raw), and that every `source` is
/// §2.1-normalized and an AGENTS.md — emit joins sources into write paths, so a `..` or
/// absolute one would escape the repo.
pub fn parse_lock(text: &str) -> Result<Lock> {
    let lock: Lock = serde_json::from_str(text)
        .map_err(|e| SteleError::input_msg(format!("malformed lock: {e}")))?;
    match lock.nodes.iter().find(|(id, n)| {
        node_id(id).as_ref() != Ok(id)
            || normalize_id(&n.source).as_ref() != Ok(&n.source)
            || !(n.source == "AGENTS.md" || n.source.ends_with("/AGENTS.md"))
    }) {
        Some((id, _)) => Err(SteleError::input_msg(format!(
            "malformed lock: node {id:?} id is not an id lexeme, or its source is not a normalized AGENTS.md (§2.1)"
        ))),
        None => Ok(lock),
    }
}

// ─── canonical serialization (the byte contract, §3.2) ────────────────────────

/// A minimal JSON tree the canonical writer emits. `Object` entries are held in
/// canonical (Unicode-scalar) key order — [`Json::object`] sorts on construction,
/// so callers may list keys in any order.
enum Json {
    Array(Vec<Self>),
    Int(i64),
    Null,
    Object(Vec<(String, Self)>),
    Str(String),
}

impl Json {
    /// An object with keys sorted into canonical (Unicode-scalar) order. Sorting
    /// `String` keys is a byte-wise compare, which for UTF-8 equals scalar order.
    fn object(mut entries: Vec<(String, Self)>) -> Self {
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        Self::Object(entries)
    }
}

/// Serialize a lock to its canonical bytes (§3.2): 2-space pretty-print, sorted
/// keys, exactly one trailing LF. This is the sole writer of the lock format.
#[must_use]
pub fn to_canonical_string(lock: &Lock) -> String {
    let mut out = String::new();
    write_json(&mut out, &lock_to_json(lock), 0);
    out.push('\n');
    out
}

fn lock_to_json(lock: &Lock) -> Json {
    Json::object(vec![
        ("adrs".to_owned(), adrs_to_json(&lock.adrs)),
        ("landmarks".to_owned(), landmarks_to_json(&lock.landmarks)),
        ("nodes".to_owned(), nodes_to_json(&lock.nodes)),
        ("version".to_owned(), Json::Int(i64::from(lock.version))),
    ])
}

fn adrs_to_json(adrs: &BTreeMap<String, Adr>) -> Json {
    Json::object(
        adrs.iter()
            .map(|(id, adr)| {
                (
                    id.clone(),
                    Json::object(vec![
                        ("number".to_owned(), Json::Int(adr.number)),
                        ("path".to_owned(), Json::Str(adr.path.clone())),
                        ("status".to_owned(), Json::Str(adr.status.clone())),
                    ]),
                )
            })
            .collect(),
    )
}

fn landmarks_to_json(landmarks: &BTreeMap<String, Landmark>) -> Json {
    Json::object(
        landmarks
            .iter()
            .map(|(slug, lm)| {
                (
                    slug.clone(),
                    Json::object(vec![
                        ("file".to_owned(), Json::Str(lm.file.clone())),
                        ("line".to_owned(), Json::Int(lm.line)),
                        ("node".to_owned(), Json::Str(lm.node.clone())),
                    ]),
                )
            })
            .collect(),
    )
}

fn nodes_to_json(nodes: &BTreeMap<String, LockNode>) -> Json {
    Json::object(
        nodes
            .iter()
            .map(|(id, node)| (id.clone(), node_to_json(node)))
            .collect(),
    )
}

fn node_to_json(node: &LockNode) -> Json {
    Json::object(vec![
        ("budget".to_owned(), opt_int(node.budget)),
        (
            "claims".to_owned(),
            Json::Array(node.claims.iter().map(claim_to_json).collect()),
        ),
        ("commands".to_owned(), str_map_to_json(&node.commands)),
        ("contains".to_owned(), str_array_to_json(&node.contains)),
        ("declared".to_owned(), declared_to_json(&node.declared)),
        (
            "extracted".to_owned(),
            Json::object(vec![(
                "imports".to_owned(),
                str_array_to_json(&node.extracted.imports),
            )]),
        ),
        ("id".to_owned(), Json::Str(node.id.clone())),
        ("kind".to_owned(), Json::Str(node.kind.clone())),
        ("purpose".to_owned(), opt_str(&node.purpose)),
        ("source".to_owned(), Json::Str(node.source.clone())),
    ])
}

fn declared_to_json(declared: &LockDeclared) -> Json {
    Json::object(vec![
        (
            "allow".to_owned(),
            Json::Array(
                declared
                    .allow
                    .iter()
                    .map(|a| {
                        Json::object(vec![
                            ("edge".to_owned(), Json::Str(a.edge.clone())),
                            ("reason".to_owned(), Json::Str(a.reason.clone())),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "decided_by".to_owned(),
            str_array_to_json(&declared.decided_by),
        ),
        ("depends".to_owned(), str_array_to_json(&declared.depends)),
    ])
}

fn claim_to_json(claim: &LockClaim) -> Json {
    Json::object(vec![
        ("anchor".to_owned(), Json::Str(claim.anchor.clone())),
        ("enforced_by".to_owned(), opt_str(&claim.enforced_by)),
        ("id".to_owned(), Json::Str(claim.id.clone())),
        ("kind".to_owned(), Json::Str(claim.kind.clone())),
        ("resolved".to_owned(), opt_str(&claim.resolved)),
        ("text".to_owned(), Json::Str(claim.text.clone())),
        ("verified".to_owned(), verified_to_json(&claim.verified)),
    ])
}

fn verified_to_json(verified: &Option<LockVerified>) -> Json {
    match verified {
        None => Json::Null,
        Some(v) => Json::object(vec![
            ("digest".to_owned(), opt_str(&v.digest)),
            ("sha".to_owned(), Json::Str(v.sha.clone())),
        ]),
    }
}

fn opt_int(value: Option<i64>) -> Json {
    value.map_or(Json::Null, Json::Int)
}

fn opt_str(value: &Option<String>) -> Json {
    value.as_ref().map_or(Json::Null, |s| Json::Str(s.clone()))
}

fn str_array_to_json(values: &[String]) -> Json {
    Json::Array(values.iter().map(|s| Json::Str(s.clone())).collect())
}

fn str_map_to_json(map: &BTreeMap<String, String>) -> Json {
    Json::object(
        map.iter()
            .map(|(k, v)| (k.clone(), Json::Str(v.clone())))
            .collect(),
    )
}

fn write_json(out: &mut String, value: &Json, depth: usize) {
    match value {
        Json::Array(items) => write_array(out, items, depth),
        Json::Int(n) => out.push_str(&n.to_string()),
        Json::Null => out.push_str("null"),
        Json::Object(entries) => write_object(out, entries, depth),
        Json::Str(s) => write_string(out, s),
    }
}

fn write_array(out: &mut String, items: &[Json], depth: usize) {
    if items.is_empty() {
        out.push_str("[]");
        return;
    }
    out.push('[');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('\n');
        push_indent(out, depth + 1);
        write_json(out, item, depth + 1);
    }
    out.push('\n');
    push_indent(out, depth);
    out.push(']');
}

fn write_object(out: &mut String, entries: &[(String, Json)], depth: usize) {
    if entries.is_empty() {
        out.push_str("{}");
        return;
    }
    out.push('{');
    for (i, (key, value)) in entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('\n');
        push_indent(out, depth + 1);
        write_string(out, key);
        out.push_str(": ");
        write_json(out, value, depth + 1);
    }
    out.push('\n');
    push_indent(out, depth);
    out.push('}');
}

fn push_indent(out: &mut String, depth: usize) {
    for _ in 0..depth * INDENT_WIDTH {
        out.push(' ');
    }
}

/// Emit a JSON string with §3.2 minimal escaping: the named escapes, C0 controls
/// as lowercase `\u00xx`, everything else (non-ASCII included) raw.
fn write_string(out: &mut String, value: &str) {
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}
