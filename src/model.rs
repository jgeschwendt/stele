//! Graph model: node kinds, schema, edge vocabulary (SPEC §2), plus the shared
//! error type and exit-code discipline (SPEC §5.3) that every phase reuses.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::result::Result as StdResult;

/// How far [`read_text`] sniffs for a NUL — git's own binary heuristic.
const BINARY_SNIFF: usize = 8 << 10;

/// SPEC §2.6: the `decided_by` decision-reference prefix.
///
/// The glyph, ONE ASCII space, then the ADR number as its filename zero-pads it
/// (`§ <NNNN>`).
pub const DECISION_PREFIX: &str = "§ ";
/// SPEC §2.4/§2.5: the landmark-anchor prefix.
///
/// The glyph, ONE ASCII space, then the slug verbatim (`※ <slug>`). The `anchor:`
/// field quotes the comment token byte for byte, so this is also the comment token's
/// prefix.
pub const LANDMARK_ANCHOR_PREFIX: &str = "※ ";
/// SPEC §2.2: `purpose` is capped at 200 characters (hard, §10 item 4).
pub const PURPOSE_MAX_CHARS: usize = 200;
/// The §2.5 slug lexeme, quoted in error messages.
const SLUG_LEXEME: &str = "[a-z0-9]+(-[a-z0-9]+)*";
/// SPEC §2.1: the system node's id — the sole non-relative id.
pub const SYSTEM_ID: &str = "/";

/// SPEC §5.3 non-zero terminations.
///
/// `0` (success) is the absence of an error, so it has no variant here. Discriminants
/// ARE the process exit codes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ExitCode {
    /// `1` — assertion failure ("repo out of spec"); Phase D populates it.
    Assertion = 1,
    /// `2` — input error: malformed block, duplicate id, unknown lock version, bad flags.
    Input = 2,
    /// `3` — internal error: IO, tree-sitter/extractor crash.
    Internal = 3,
}

/// A terminating error carrying the §5.3 exit class plus, where known, the
/// offending `file:line` the process contract requires build to print.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SteleError {
    /// The §5.3 exit class the process terminates with.
    pub exit: ExitCode,
    /// The offending file, when the error has one.
    pub file: Option<PathBuf>,
    /// The offending line within `file`, when known.
    pub line: Option<usize>,
    /// The human-readable explanation, printed after any `file:line`.
    pub message: String,
}

impl SteleError {
    /// An input error (exit 2) anchored at a concrete `file:line`.
    #[inline]
    pub fn input<File: AsRef<Path>, Text: Into<String>>(
        file: File,
        line: usize,
        message: Text,
    ) -> Self {
        Self {
            exit: ExitCode::Input,
            file: Some(file.as_ref().to_path_buf()),
            line: Some(line),
            message: message.into(),
        }
    }

    /// An input error (exit 2) with no line context (bad flags, missing subcommand).
    #[inline]
    pub fn input_msg<Text: Into<String>>(message: Text) -> Self {
        Self {
            exit: ExitCode::Input,
            file: None,
            line: None,
            message: message.into(),
        }
    }

    /// An internal error (exit 3): IO failure or a would-be panic.
    #[inline]
    pub fn internal<Text: Into<String>>(message: Text) -> Self {
        Self {
            exit: ExitCode::Internal,
            file: None,
            line: None,
            message: message.into(),
        }
    }
}

impl fmt::Display for SteleError {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.file.as_ref(), self.line) {
            (Some(path), Some(line)) => {
                write!(f, "{}:{}: {}", path.display(), line, self.message)
            }
            _ => write!(f, "{}", self.message),
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the defaults are right; `description` and `cause` are deprecated"
)]
impl Error for SteleError {}

/// Result specialized to [`SteleError`]; the shared return type across phases.
pub type Result<T> = StdResult<T, SteleError>;

/// Node kinds: the §2.1 primary altitudes.
///
/// The auxiliary `adr`/`anchor` kinds compile into the lock's `adrs{}`/`landmarks{}`
/// maps, never into a node.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum NodeKind {
    /// A leaf node: a directory's code and its claims.
    Component,
    /// A node that groups nested nodes.
    Container,
    /// The repo-root node, id [`SYSTEM_ID`].
    System,
}

impl NodeKind {
    /// Lowercase wire form (the lock's `kind` string, §3.2).
    #[inline]
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Component => "component",
            Self::Container => "container",
            Self::System => "system",
        }
    }
}

/// Whether a claim is an invariant or a hazard.
///
/// The lock's required discriminator, so the two round-trip through one `claims[]`
/// array (§3.2).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ClaimKind {
    /// A risk the code carries, anchored like an invariant.
    Hazard,
    /// A property the code must keep holding.
    Invariant,
}

impl ClaimKind {
    /// Lowercase wire form (the lock's claim `kind` string, §3.2).
    #[inline]
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hazard => "hazard",
            Self::Invariant => "invariant",
        }
    }
}

/// The resolution status of a claim's anchor (§2.4).
///
/// A compiled-only marker set by build's anchor resolution and kept in memory for
/// Phase D referential (§4.1). It carries the distinction the serialized `resolved`
/// (a `file:line` or `null`) cannot: an unresolved anchor (0 occurrences/definitions)
/// versus an ambiguous `<path>#<symbol>` anchor (>1 definitions), which §4.1 reports
/// differently.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum Resolution {
    /// A `<path>#<symbol>` anchor matching more than one named definition.
    Ambiguous,
    /// Not yet resolved — the parse-time default, before build runs resolution.
    #[default]
    Pending,
    /// The anchor resolved to exactly one location (`resolved` is `Some`).
    Resolved,
    /// The anchor matched zero occurrences/definitions (`resolved` is `None`).
    Unresolved,
}

/// A claim (§2.4): an authored invariant/hazard plus the slots later phases fill.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Claim {
    /// The authored `anchor:` the claim hangs on.
    pub anchor: String,
    /// The authored `enforced_by:` pointer, when present.
    pub enforced_by: Option<String>,
    /// Whether the claim is an invariant or a hazard.
    pub kind: ClaimKind,
    /// The unresolved-vs-ambiguous distinction for §4.1, not serialized (§2.4).
    pub resolution: Resolution,
    /// `file:line` recomputed every build (§2.4).
    pub resolved: Option<String>,
    /// The slug derived from `anchor` (§2.4): the claim's lock `id` and the tail of
    /// its `<node-id>/<slug>` address. Derived at build, never authored.
    pub slug: String,
    /// The authored `claim:` prose; serialized as `text` in the lock (§3.2).
    pub text: String,
    /// `{sha, digest}` stamped by build (§4.5).
    pub verified: Option<Verified>,
}

impl Claim {
    /// Assemble an authored claim; compiled slots start empty.
    ///
    /// `slug` is the [`derive_slug`] output for `anchor` (§2.4).
    #[inline]
    #[must_use]
    pub const fn authored(
        kind: ClaimKind,
        text: String,
        anchor: String,
        enforced_by: Option<String>,
        slug: String,
    ) -> Self {
        Self {
            anchor,
            enforced_by,
            kind,
            resolution: Resolution::Pending,
            resolved: None,
            slug,
            text,
            verified: None,
        }
    }
}

/// Freshness watermark (§4.5); `digest` is `None` only for a parser-less language.
///
/// The anchored file's language has no bundled parser then (§2.4).
#[derive(Clone, Debug)]
#[expect(clippy::exhaustive_structs, reason = "plain data the tests construct")]
pub struct Verified {
    /// The AST digest of the claim's enclosing region, when the language has a parser.
    pub digest: Option<String>,
    /// The commit the claim was last verified at.
    pub sha: String,
}

/// A tolerated cross-boundary edge (§4.2).
///
/// `reason` is mandatory and surfaced verbatim in `check --report`.
#[derive(Clone, Debug)]
#[expect(clippy::exhaustive_structs, reason = "plain data the tests construct")]
pub struct Allow {
    /// The tolerated `<from> -> <to>` edge.
    pub edge: String,
    /// Why the edge is tolerated.
    pub reason: String,
}

/// Authored edges (§2.2/§2.3). `imports`/`contains` are derived elsewhere.
#[derive(Clone, Debug, Default)]
#[expect(clippy::exhaustive_structs, reason = "plain data the tests construct")]
pub struct Edges {
    /// Tolerated cross-boundary edges, each with its reason.
    pub allow: Vec<Allow>,
    /// Decision references (`§ <NNNN>`) the node answers to.
    pub decided_by: Vec<String>,
    /// Declared dependencies on other node ids.
    pub depends: Vec<String>,
}

/// A compiled node: authored fields (§2.2) plus derived slots later phases fill.
#[derive(Clone, Debug)]
#[expect(clippy::exhaustive_structs, reason = "plain data the tests construct")]
pub struct Node {
    /// The token budget, when declared.
    pub budget: Option<u64>,
    /// Named commands the node documents.
    pub commands: BTreeMap<String, String>,
    /// Ids of directly-nested child nodes; compiled-only (§2.2), filled by Phase C.
    pub contains: Vec<String>,
    /// The authored edges.
    pub edges: Edges,
    /// Ids the node's code imports; compiled-only (§2.2), filled by Phase C.
    pub extracted_imports: Vec<String>,
    /// The authored hazards.
    pub hazards: Vec<Claim>,
    /// The normalized node id.
    pub id: String,
    /// The authored invariants.
    pub invariants: Vec<Claim>,
    /// Which §2.1 altitude the node sits at.
    pub kind: NodeKind,
    /// The authored one-line purpose, when declared.
    pub purpose: Option<String>,
    /// The AGENTS.md that declared this node (repo-root-relative); provenance for
    /// duplicate-id reporting (§2.1, Phase B2) and error context.
    pub source: PathBuf,
}

/// A single comment-anchor occurrence (§2.4).
///
/// Where a landmark/claim glyph token (§2.5) was found, repo-root-relative.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Occurrence {
    /// The repo-root-relative file holding the token.
    pub file: String,
    /// The 1-based line of the token.
    pub line: usize,
}

/// One cross-node import reference occurrence (§4.2).
///
/// The importing file, the line the reference sits on, and that line's source text
/// (e.g. the `alias …` line). Retained in memory for the structural class's violation
/// locations (EXAMPLE 8.1); NEVER serialized — the lock carries only the de-duplicated
/// target ids in `extracted.imports`.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[non_exhaustive]
pub struct ImportRef {
    /// The importing file.
    pub file: String,
    /// The 1-based line the reference sits on.
    pub line: usize,
    /// That line's source text.
    pub text: String,
}

/// A claim back-reference occurrence — a `⊨ <node-id>/<slug>` comment token (§2.5).
///
/// The address is stored verbatim (glyph-free, as authored after the space);
/// resolution against declared claims is Phase D referential (§4.1).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ClaimAnchor {
    /// The `<node-id>/<slug>` address as authored.
    pub addr: String,
    /// The file holding the token.
    pub file: String,
    /// The 1-based line of the token.
    pub line: usize,
}

/// The compiled comment-anchor index (§2.4).
///
/// Every occurrence per slug is retained (cardinality feeds §4.1); only the single
/// winner per slug reaches the lock's `landmarks{}` map (§3.2), so build stays exit-0
/// even on duplicates.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct AnchorData {
    /// Every claim-token occurrence (resolution deferred to §4.1).
    pub claims: Vec<ClaimAnchor>,
    /// slug → every landmark-token occurrence, insertion order preserved.
    pub landmarks: BTreeMap<String, Vec<Occurrence>>,
}

impl AnchorData {
    /// The winning occurrence for a landmark slug (§3.2).
    ///
    /// The lexicographically smallest `(file, line)`, or `None` when the slug has zero
    /// occurrences.
    #[inline]
    #[must_use]
    pub fn winner(&self, slug: &str) -> Option<&Occurrence> {
        self.landmarks.get(slug)?.iter().min_by(|left, right| {
            (left.file.as_str(), left.line).cmp(&(right.file.as_str(), right.line))
        })
    }
}

/// A compiled ADR index entry (§2.6): the number and status parsed from an
/// `<adrdir>/NNNN-*.md` file.
///
/// Keyed in the lock by [`AdrEntry::id`] — the path-derived `<adrdir>/<NNNN>`, the
/// resolved form of an authored `§ <NNNN>` token (§3.2).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct AdrEntry {
    /// `<adrdir>/<NNNN>` with the zero-padded number verbatim — the number an authored
    /// `decided_by` token (§2.6) resolves against.
    pub id: String,
    /// The ADR number parsed from the filename.
    pub number: i64,
    /// The ADR file's repo-root-relative path.
    pub path: String,
    /// The lowercased first token of the file's `Status:` line (§4.1 checks it).
    pub status: String,
}

/// The aggregated graph. B1 collects nodes; Phase C adds the anchor index and the
/// ADR index and keys nodes by id with duplicate detection.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct Graph {
    /// The compiled ADR index (§2.6), sorted into the lock's `adrs{}` map.
    pub adrs: Vec<AdrEntry>,
    /// The compiled comment-anchor index (§2.4), retained in memory for §4.1.
    pub anchors: AnchorData,
    /// Per cross-node import edge `(from node id, to node id)` → each contributing
    /// reference occurrence (§4.2), retained in memory for the structural class's
    /// violation locations. NOT serialized into the lock.
    pub import_edges: BTreeMap<(String, String), Vec<ImportRef>>,
    /// The declared nodes, in discovery order.
    pub nodes: Vec<Node>,
}

impl Graph {
    /// Add a node, rejecting an id already held (§2.1 duplicate-id gate).
    ///
    /// Ids are assumed already normalized ([`normalize_id`]); the error names BOTH
    /// declaring files and is a §5.3 input error (exit 2).
    #[inline]
    pub fn insert(&mut self, node: Node) -> Result<()> {
        if let Some(existing) = self.nodes.iter().find(|other| other.id == node.id) {
            return Err(SteleError::input_msg(format!(
                "duplicate node id {:?}: declared by both {} and {}",
                node.id,
                existing.source.display(),
                node.source.display(),
            )));
        }
        self.nodes.push(node);
        Ok(())
    }

    /// Resolve a claim address (§2.4).
    ///
    /// Accepts the full `<node-id>/<slug>` and the last-path-segment abbreviation
    /// `<segment>/<slug>` (resolved only when the segment names exactly one node
    /// across the graph).
    #[inline]
    #[must_use]
    pub fn resolve_claim(&self, address: &str) -> ClaimLookup<'_> {
        let Some((node_part, slug)) = address.rsplit_once('/') else {
            return ClaimLookup::NotFound;
        };
        // The system id `/` splits to an empty node_part with the leading slash
        // consumed; restore it so `//<slug>` addresses the system node.
        let node_part = if node_part.is_empty() && address.starts_with('/') {
            SYSTEM_ID
        } else {
            node_part
        };

        // An exact id match wins outright (ids are unique after dedup); otherwise node_part
        // is a final-segment abbreviation, resolved only when it names exactly one node
        // (§2.4 "unambiguous across the graph").
        let mut matches = self
            .nodes
            .iter()
            .filter(|n| n.id.rsplit('/').next().unwrap_or(n.id.as_str()) == node_part);
        let node = match self.nodes.iter().find(|n| n.id == node_part) {
            Some(node) => node,
            None => match (matches.next(), matches.next()) {
                (Some(node), None) => node,
                (None, _) => return ClaimLookup::NotFound,
                _ => return ClaimLookup::Ambiguous,
            },
        };
        node.invariants
            .iter()
            .chain(&node.hazards)
            .find(|claim| claim.slug == slug)
            .map_or(ClaimLookup::NotFound, |claim| {
                ClaimLookup::Found(ClaimRef {
                    claim,
                    node_id: &node.id,
                })
            })
    }

    /// The territory index (§4.2): a queryable owner-lookup over the node set.
    #[inline]
    #[must_use]
    pub fn territory(&self) -> Territory {
        Territory {
            dirs: self
                .nodes
                .iter()
                .map(|node| (declaring_dir(&node.source), node.id.clone()))
                .collect(),
        }
    }
}

/// A resolved claim plus the id of the node that declares it.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct ClaimRef<'graph> {
    /// The claim the address named.
    pub claim: &'graph Claim,
    /// The id of the node declaring `claim`.
    pub node_id: &'graph str,
}

/// The outcome of [`Graph::resolve_claim`].
///
/// `Ambiguous` is distinct from `NotFound` so callers (blame, claim back-references)
/// can report a bare abbreviation that matches multiple nodes.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum ClaimLookup<'graph> {
    /// The abbreviation matches more than one node.
    Ambiguous,
    /// The address named exactly one declared claim.
    Found(ClaimRef<'graph>),
    /// No node or no claim matched the address.
    NotFound,
}

/// The territory attribution index (§4.2).
///
/// Maps each declaring directory (the parent of an AGENTS.md, repo-root-relative; `""`
/// for the repo root) to its node id. The owner of a file is the node whose territory
/// directory is its DEEPEST ancestor — deepest-prefix wins, which is exactly "declared
/// directory MINUS nested territories" (a file inside a child's directory is owned by
/// the child, never the parent).
#[derive(Debug, Default)]
pub struct Territory {
    // Sorted (declaring-dir, node-id); `""` is the repo root (system node).
    dirs: BTreeMap<String, String>,
}

impl Territory {
    /// The id of the node owning `file` (repo-root-relative).
    ///
    /// `None` when no node's territory contains it (only possible when no system node
    /// was declared; a system node's `""` directory is an ancestor of every path).
    /// Non-inheriting: the deepest containing directory wins.
    #[inline]
    #[must_use]
    pub fn owner(&self, file: &str) -> Option<&str> {
        let file = normalize_id(file).ok()?;
        let file = if file == SYSTEM_ID { "" } else { &file };
        self.dirs
            .iter()
            .filter(|&(dir, _)| dir_contains(dir, file))
            .max_by_key(|&(dir, _)| dir.len())
            .map(|(_, id)| id.as_str())
    }
}

/// A node's declaring directory (§4.2): the repo-root-relative parent of its source
/// AGENTS.md, `""` for the repo root.
#[inline]
#[must_use]
pub fn declaring_dir(source: &Path) -> String {
    match source.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_string_lossy().replace('\\', "/"),
        _ => String::new(),
    }
}

/// Decode the ADR number an authored `decided_by` token names (§2.6).
///
/// The digits after [`DECISION_PREFIX`], which must be non-empty and all ASCII.
/// Anything else — the pre-0.3.0 ADR-path form included — is a §5.3 input error
/// message.
#[inline]
pub fn decision_number(token: &str) -> StdResult<&str, String> {
    let digits = token.strip_prefix(DECISION_PREFIX).unwrap_or_default();
    if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
        Ok(digits)
    } else {
        Err(format!(
            "decided_by entry {token:?} is not a decision reference; write \
             \"{DECISION_PREFIX}<NNNN>\" — the glyph, one space, and the ADR number as \
             its filename zero-pads it (§2.6)"
        ))
    }
}

/// Derive a claim's slug from its `anchor` (§2.4).
///
/// A landmark anchor ([`LANDMARK_ANCHOR_PREFIX`] then the slug) yields the remainder
/// verbatim; a `<path>#<symbol>` anchor yields `<symbol>` lowercased with each maximal
/// run of non-`[a-z0-9]` collapsed to a single `-` and leading/trailing `-` stripped.
/// Either way the result must satisfy the §2.5 slug lexeme `[a-z0-9]+(-[a-z0-9]+)*`,
/// and the anchor is one line (no line break or control character past the landmark
/// prefix); a malformed slug or anchor is a §5.3 input error (exit 2).
#[inline]
pub fn derive_slug(anchor: &str) -> StdResult<String, String> {
    let landmark = anchor.strip_prefix(LANDMARK_ANCHOR_PREFIX);
    if let Some(bad) = landmark
        .unwrap_or(anchor)
        .chars()
        .find(|&ch| unrenderable(ch))
    {
        return Err(format!(
            "anchor must not contain {bad:?}: {anchor:?} (§2.4)"
        ));
    }
    let slug = landmark.map_or_else(
        || {
            // `<path>#<symbol>` — the symbol is the tail past the last `#`, lowercased
            // with each run of non-alphanumerics collapsed to one `-`, edges stripped
            let mut out = String::new();
            let mut pending_dash = false;
            for ch in anchor.rsplit('#').next().unwrap_or(anchor).chars() {
                if ch.is_ascii_alphanumeric() {
                    if pending_dash && !out.is_empty() {
                        out.push('-');
                    }
                    out.push(ch.to_ascii_lowercase());
                    pending_dash = false;
                } else {
                    pending_dash = true;
                }
            }
            out
        },
        String::from,
    );
    if is_valid_slug(&slug) {
        Ok(slug)
    } else {
        Err(format!(
            "anchor {anchor:?} derives the slug {slug:?}, which is not a valid slug \
             (§2.5: {SLUG_LEXEME})"
        ))
    }
}

/// Whether territory directory `dir` (`""` = root) contains repo-relative `file`.
///
/// Equal, or a path-segment ancestor — `apps/web` contains `apps/web/x` but not
/// `apps/website`.
#[inline]
#[must_use]
pub fn dir_contains(dir: &str, file: &str) -> bool {
    dir.is_empty()
        || file == dir
        || file
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether `addr` is a well-formed claim address `<node-id>/<slug>` (§2.4/§2.5).
///
/// At least one `/`, a valid slug after the last one, and a non-empty, normalizable
/// node id before it. The §2.5 silent-prose rule turns a `false` here into "this `⊨`
/// is prose", never an error.
#[inline]
#[must_use]
pub fn is_claim_address(addr: &str) -> bool {
    let Some((node, slug)) = addr.rsplit_once('/') else {
        return false;
    };
    !node.is_empty() && is_valid_slug(slug) && normalize_id(node).is_ok()
}

/// The §2.5 slug lexeme check: one or more `[a-z0-9]` groups joined by single `-`,
/// with no leading, trailing, or doubled hyphen.
#[inline]
#[must_use]
pub fn is_valid_slug(slug: &str) -> bool {
    if slug.is_empty() || slug.starts_with('-') || slug.ends_with('-') {
        return false;
    }
    let mut prev_dash = false;
    for ch in slug.chars() {
        match ch {
            'a'..='z' | '0'..='9' => prev_dash = false,
            '-' if !prev_dash => prev_dash = true,
            _ => return false,
        }
    }
    true
}

/// A node id or edge target (§2.1): [`normalize_id`], then the id lexeme.
///
/// No line break, control character, `|`, or backtick, so an id renders verbatim on any
/// generated line or cell.
#[inline]
pub fn node_id(raw: &str) -> StdResult<String, String> {
    let id = normalize_id(raw)?;
    id.chars()
        .find(|&ch| unrenderable(ch) || matches!(ch, '|' | '`'))
        .map_or(Ok(id), |bad| {
            Err(format!("id must not contain {bad:?}: {raw:?}"))
        })
}

/// Id normalization (§2.1), applied before any comparison/dedup/lock write.
///
/// Strip a leading `./`, normalize `\` → `/`, collapse repeated `/`, strip a trailing
/// `/`, reject `..` and OS-absolute paths. The system node's id is the single `/`.
#[inline]
pub fn normalize_id(raw: &str) -> StdResult<String, String> {
    let slashed = raw.replace('\\', "/");
    if slashed.starts_with('/') && slashed != "/" {
        return Err(format!(
            "id must be repo-root-relative, not absolute: {raw:?}"
        ));
    }
    let mut segments = Vec::new();
    for segment in slashed.split('/') {
        match segment {
            "" | "." => {}
            ".." => return Err(format!("id must not contain '..': {raw:?}")),
            other => segments.push(other),
        }
    }
    if segments.is_empty() {
        // Empty, "/", "./", "." all denote the system node.
        return Ok(SYSTEM_ID.to_owned());
    }
    Ok(segments.join("/"))
}

/// Read a tracked path, `Ok(None)` when there is nothing to read there.
///
/// A file deleted from the working tree without staging, a committed dangling symlink
/// (`NotFound` = target gone; `NotADirectory` = a path component of a symlink target is
/// a non-dir), or a directory `git ls-files` lists as one entry — a gitlink (submodule)
/// or a symlink to a directory (`IsADirectory`). Each makes a scan/extractor/migrate
/// skip the path rather than abort; a claim anchored in it falls to Unresolved (§4.1),
/// never a fatal exit 3. Any other IO failure is a §5.3 internal error naming `file`.
#[inline]
pub fn read_tracked(path: &Path, file: &str) -> Result<Option<Vec<u8>>> {
    use std::io::ErrorKind::{IsADirectory, NotADirectory, NotFound};
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if matches!(error.kind(), IsADirectory | NotADirectory | NotFound) => Ok(None),
        Err(error) => Err(SteleError::internal(format!("read {file}: {error}"))),
    }
}

/// [`read_tracked`] minus a binary blob (PNG, font, icon) the scan skips rather than
/// aborting on (§2.4): `Ok(None)` also for a NUL in the first 8 KiB.
#[inline]
pub fn read_source(path: &Path, file: &str) -> Result<Option<Vec<u8>>> {
    Ok(read_tracked(path, file)?
        .filter(|bytes| !bytes.iter().take(BINARY_SNIFF).any(|&byte| byte == 0)))
}

/// [`read_source`] as text: any non-UTF-8 bytes decode lossily.
///
/// A legacy-encoded source (Latin-1, CP1252) keeps its ASCII imports and tokens instead
/// of vanishing from the graph. Never for node sources (AGENTS.md): an invalid-UTF-8
/// node source is a hard input error, not a skip.
#[inline]
pub fn read_text(path: &Path, file: &str) -> Result<Option<String>> {
    Ok(read_source(path, file)?.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
}

/// Whitespace other than the ASCII space, or a control character: barred from ids and anchors
/// (§2.1, §2.4) — either could break a generated line.
const fn unrenderable(ch: char) -> bool {
    ch != ' ' && (ch.is_whitespace() || ch.is_control())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, source: &str, claims: &[&str]) -> Node {
        Node {
            budget: None,
            commands: BTreeMap::new(),
            contains: Vec::new(),
            edges: Edges::default(),
            extracted_imports: Vec::new(),
            hazards: Vec::new(),
            id: id.to_owned(),
            invariants: claims
                .iter()
                .map(|anchor| {
                    Claim::authored(
                        ClaimKind::Invariant,
                        "prose".to_owned(),
                        (*anchor).to_owned(),
                        None,
                        derive_slug(anchor).expect("valid anchor in fixture"),
                    )
                })
                .collect(),
            kind: NodeKind::Component,
            purpose: None,
            source: PathBuf::from(source),
        }
    }

    /// The acme fixture's node shape: (id, declaring AGENTS.md).
    fn acme_graph() -> Graph {
        let shape = [
            ("/", "AGENTS.md"),
            ("apps/web", "apps/web/AGENTS.md"),
            ("apps/web/lib/billing", "apps/web/lib/billing/AGENTS.md"),
            ("apps/web/lib/store", "apps/web/lib/store/AGENTS.md"),
            ("apps/worker", "apps/worker/AGENTS.md"),
            ("packages/shared", "packages/shared/AGENTS.md"),
        ];
        let mut graph = Graph::default();
        for (id, source) in shape {
            graph.insert(node(id, source, &[])).unwrap();
        }
        graph
    }

    // ─── id normalization (§2.1) ─────────────────────────────────────────────

    #[test]
    fn normalize_id_strips_leading_dot_slash_and_trailing_slash() {
        assert_eq!(normalize_id("./apps/web/").unwrap(), "apps/web");
    }

    #[test]
    fn normalize_id_collapses_repeated_slashes() {
        assert_eq!(normalize_id("apps//web///lib").unwrap(), "apps/web/lib");
    }

    #[test]
    fn normalize_id_normalizes_backslashes() {
        assert_eq!(normalize_id("apps\\web\\lib").unwrap(), "apps/web/lib");
    }

    #[test]
    fn normalize_id_maps_root_forms_to_system_id() {
        for raw in ["", "/", ".", "./"] {
            assert_eq!(normalize_id(raw).unwrap(), SYSTEM_ID, "{raw:?}");
        }
    }

    #[test]
    fn normalize_id_rejects_parent_segments() {
        assert!(normalize_id("apps/../etc").is_err(), "parent segment");
    }

    #[test]
    fn normalize_id_rejects_absolute_paths() {
        assert!(normalize_id("/etc/passwd").is_err(), "absolute path");
    }

    // ─── claim slugs (§2.4/§2.5) ──────────────────────────────────────────────

    #[test]
    fn derive_slug_takes_landmark_remainder_verbatim() {
        assert_eq!(derive_slug("※ refund-cap").unwrap(), "refund-cap");
    }

    #[test]
    fn derive_slug_collapses_path_symbol_anchor() {
        assert_eq!(derive_slug("refund.ex#changeset").unwrap(), "changeset");
        assert_eq!(derive_slug("money.ts#MoneyType").unwrap(), "moneytype");
    }

    #[test]
    fn derive_slug_collapses_non_alphanumeric_runs_to_single_hyphen() {
        assert_eq!(
            derive_slug("m.ex#handle_webhook!").unwrap(),
            "handle-webhook"
        );
        assert_eq!(derive_slug("m.ex#__MODULE__").unwrap(), "module");
    }

    #[test]
    fn derive_slug_rejects_malformed_landmark_slug() {
        for anchor in ["※ Refund-Cap", "※ refund--cap", "※ -cap", "※ cap-", "※ "] {
            assert!(derive_slug(anchor).is_err(), "{anchor:?}");
        }
    }

    #[test]
    fn decision_number_takes_the_digits_after_the_glyph() {
        assert_eq!(decision_number("§ 0007").unwrap(), "0007");
        assert_eq!(decision_number("§ 7").unwrap(), "7");
    }

    #[test]
    fn decision_number_rejects_every_other_shape() {
        for token in ["adr/0007", "§0007", "§  0007", "§ ", "§ seven", "0007"] {
            assert!(decision_number(token).is_err(), "{token:?}");
        }
    }

    #[test]
    fn claim_address_needs_a_node_id_and_a_slug_tail() {
        assert!(is_claim_address("billing/refund-cap"), "short form");
        assert!(
            is_claim_address("apps/web/lib/billing/refund-cap"),
            "full form"
        );
    }

    #[test]
    fn claim_address_rejects_prose_payloads() {
        // No slash, a bad tail slug, an empty node id, and an escaping node id.
        for addr in ["is", "node/Bad_Slug", "/refund-cap", "../x/refund-cap"] {
            assert!(!is_claim_address(addr), "{addr:?}");
        }
    }

    #[test]
    fn derive_slug_rejects_symbol_with_no_alphanumerics() {
        assert!(derive_slug("m.ex#___").is_err(), "no alphanumerics");
    }

    // ─── duplicate-id gate (§2.1) ─────────────────────────────────────────────

    #[test]
    fn insert_rejects_duplicate_id_naming_both_files() {
        let mut graph = Graph::default();
        graph
            .insert(node("apps/web", "apps/web/AGENTS.md", &[]))
            .unwrap();
        let err = graph
            .insert(node("apps/web", "packages/shared/AGENTS.md", &[]))
            .unwrap_err();
        assert_eq!(err.exit, ExitCode::Input);
        assert!(
            err.message.contains("apps/web/AGENTS.md"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("packages/shared/AGENTS.md"),
            "{}",
            err.message
        );
    }

    // ─── territory attribution (§4.2), acme shape ─────────────────────────────

    #[test]
    fn territory_attributes_root_files_to_system_node() {
        let territory = acme_graph().territory();
        assert_eq!(territory.owner("README.md"), Some("/"));
        assert_eq!(territory.owner("mix.exs"), Some("/"));
    }

    #[test]
    fn territory_is_non_inheriting_child_owns_its_files() {
        let territory = acme_graph().territory();
        // A file inside billing belongs to billing, never the enclosing apps/web.
        assert_eq!(
            territory.owner("apps/web/lib/billing/refund.ex"),
            Some("apps/web/lib/billing")
        );
        assert_eq!(
            territory.owner("apps/web/lib/store/cart.ex"),
            Some("apps/web/lib/store")
        );
        // A file directly under apps/web, outside every child, belongs to apps/web.
        assert_eq!(territory.owner("apps/web/lib/router.ex"), Some("apps/web"));
    }

    #[test]
    fn territory_does_not_prefix_match_sibling_directories() {
        // `apps/worker` must not claim files under a hypothetical `apps/workerx`.
        let territory = acme_graph().territory();
        assert_eq!(territory.owner("apps/workerx/lib/x.ex"), Some("/"));
        assert_eq!(
            territory.owner("packages/shared/src/money.ts"),
            Some("packages/shared")
        );
    }

    // ─── claim address resolution (§2.4) ──────────────────────────────────────

    #[test]
    fn resolve_claim_by_full_node_id() {
        let mut graph = acme_graph();
        graph.nodes[2] = node(
            "apps/web/lib/billing",
            "apps/web/lib/billing/AGENTS.md",
            &["※ refund-cap"],
        );
        let found = graph.resolve_claim("apps/web/lib/billing/refund-cap");
        assert!(matches!(
            found,
            ClaimLookup::Found(ClaimRef { node_id, claim })
                if node_id == "apps/web/lib/billing" && claim.slug == "refund-cap"
        ));
    }

    #[test]
    fn resolve_claim_by_unambiguous_abbreviation() {
        let mut graph = acme_graph();
        graph.nodes[2] = node(
            "apps/web/lib/billing",
            "apps/web/lib/billing/AGENTS.md",
            &["※ refund-cap"],
        );
        // `billing/refund-cap` abbreviates the full id to its final segment.
        assert!(matches!(
            graph.resolve_claim("billing/refund-cap"),
            ClaimLookup::Found(ClaimRef { node_id, .. }) if node_id == "apps/web/lib/billing"
        ));
    }

    #[test]
    fn resolve_claim_abbreviation_is_ambiguous_across_collision() {
        // Two nodes share the final segment `core`; the abbreviation cannot resolve.
        let mut graph = Graph::default();
        graph
            .insert(node("apps/web/core", "apps/web/core/AGENTS.md", &["※ x"]))
            .unwrap();
        graph
            .insert(node(
                "apps/worker/core",
                "apps/worker/core/AGENTS.md",
                &["※ x"],
            ))
            .unwrap();
        assert!(matches!(
            graph.resolve_claim("core/x"),
            ClaimLookup::Ambiguous
        ));
        // The full id disambiguates.
        assert!(matches!(
            graph.resolve_claim("apps/web/core/x"),
            ClaimLookup::Found(_)
        ));
    }

    #[test]
    fn resolve_claim_missing_slug_is_not_found() {
        let graph = acme_graph();
        // A missing slug, an unknown abbreviation, and a slash-free address.
        for addr in ["apps/web/nonexistent", "nowhere/x", "noslash"] {
            assert!(
                matches!(graph.resolve_claim(addr), ClaimLookup::NotFound),
                "{addr}"
            );
        }
    }

    // ─── intra-node duplicate slug (§2.4) via the parse layer is covered in parse.rs;
    //     here we assert the resolver never sees a duplicate because slugs are unique.
}
