//! Typed-block parsing from AGENTS.md sources (SPEC §3.1).
//!
//! Locate the single `stele` fenced block, then strict-deserialize it into the typed model
//! (§2.2). Two layers. A markdown fence scanner finds the authored block and its file-line
//! offset; strict serde deserialization (`deny_unknown_fields`) turns the block body into the
//! model, with every §5.3 input-error condition mapped to a `file:line` error. Line numbers
//! come from the YAML crate's `location()`, rebased onto the block's start line so errors
//! report the real file position.

use crate::anchors::{HTML_COMMENT_CLOSE, HTML_COMMENT_OPEN};
use crate::model::{
    Allow, Claim, ClaimKind, Edges, Node, NodeKind, PURPOSE_MAX_CHARS, Result, SYSTEM_ID,
    SteleError, decision_number, derive_slug, node_id,
};
use crate::sys::{Event, first_refusal};
use serde::Deserialize;
use serde::de::{Deserializer, Error as DeError, MapAccess, Visitor};
use std::collections::{BTreeMap, HashMap};
use std::fmt::{Formatter, Result as FmtResult};
use std::path::Path;
use std::result::Result as StdResult;

/// §2.2's YAML subset: the most bytes a block body may hold.
const BODY_MAX_BYTES: usize = 64 * 1024;
/// §2.2's YAML subset: the deepest a block may nest sequences and mappings.
const DEPTH_MAX: usize = 64;
/// The trailing `-->` every marker line closes with.
pub(crate) const MARKER_CLOSE: &str = "-->";
/// `CommonMark`: an opening fence may be indented at most this many spaces.
const MAX_FENCE_INDENT: usize = 3;
/// `CommonMark`: a code fence is a run of at least this many fence characters.
const MIN_FENCE_LEN: usize = 3;
/// The opening-marker prefix: `<!-- @stele`, then an OPTIONAL region name (and any
/// free annotation) then `-->` (§3.1 item 2).
pub(crate) const REGION_BEGIN_PREFIX: &str = "<!-- @stele";
/// The region name an opening marker without one carries — `router`, the only name
/// v1 emits (§3.1 item 2).
pub(crate) const REGION_DEFAULT_NAME: &str = "router";
/// The closing marker, matched exactly (after trimming) — no name, no annotation.
pub(crate) const REGION_END_MARKER: &str = "<!-- @end -->";
/// The fenced-block info-string language that marks the authored node block.
pub(crate) const STELE_INFO: &str = "stele";

/// The authored `kind` (§2.1); only these three are declarable.
///
/// `adr`/`anchor` are compiled, never authored — an unknown variant is a §5.3 input error,
/// which `deny_unknown_fields`-style variant rejection produces automatically.
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum AuthoredKind {
    Component,
    Container,
    System,
}

/// One fenced code block found while scanning.
///
/// Its info-string language, body and the 1-based file lines of its opening and closing
/// fences (block-range reporting).
struct Fence {
    body: String,
    close_line: usize,
    info: String,
    open_line: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAllow {
    edge: String,
    reason: String,
}

/// The `stele` block body, mirroring §2.2 exactly.
///
/// `deny_unknown_fields` makes any stray key a §5.3 input error; `kind` is the sole required
/// field.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBlock {
    #[serde(default)]
    budget: Option<u64>,
    #[serde(default, deserialize_with = "unique_commands")]
    commands: BTreeMap<String, String>,
    #[serde(default)]
    edges: RawEdges,
    #[serde(default)]
    hazards: Vec<RawClaim>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    invariants: Vec<RawClaim>,
    kind: AuthoredKind,
    #[serde(default)]
    purpose: Option<String>,
}

/// `claim` and `anchor` are required (a missing one is a serde error); emptiness is
/// caught by the hearsay gate in [`parse_agents_file`] (§2.4).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawClaim {
    anchor: String,
    claim: String,
    #[serde(default)]
    enforced_by: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEdges {
    #[serde(default)]
    allow: Vec<RawAllow>,
    #[serde(default)]
    decided_by: Vec<String>,
    #[serde(default)]
    depends: Vec<String>,
}

/// A located generated region (§3.1 item 2): the single marker-fenced span `emit` owns.
///
/// `content_start`/`content_end` bracket the engine-owned bytes strictly between the markers
/// (the begin marker line's trailing LF through the byte before the end marker line), so the
/// markers and everything outside them stay verbatim.
#[derive(Debug)]
#[non_exhaustive]
pub struct Region {
    /// Byte offset where the engine-owned content ends.
    pub content_end: usize,
    /// Byte offset where the engine-owned content starts.
    pub content_start: usize,
    /// The region's name; `router` when the begin marker carries none.
    pub name: String,
}

impl From<AuthoredKind> for NodeKind {
    #[inline]
    fn from(kind: AuthoredKind) -> Self {
        match kind {
            AuthoredKind::Component => Self::Component,
            AuthoredKind::Container => Self::Container,
            AuthoredKind::System => Self::System,
        }
    }
}

/// Lower a claim list into typed [`Claim`]s, deriving each slug from its anchor (§2.4).
///
/// A malformed derived slug is a §5.3 input error anchored at the block fence.
fn build_claims(
    rel_path: &Path,
    fence_line: usize,
    raw: Vec<RawClaim>,
    kind: ClaimKind,
) -> Result<Vec<Claim>> {
    raw.into_iter()
        .map(|raw_claim| {
            let slug = derive_slug(&raw_claim.anchor)
                .map_err(|message| SteleError::input(rel_path, fence_line, message))?;
            Ok(Claim::authored(
                kind,
                raw_claim.claim,
                raw_claim.anchor,
                raw_claim.enforced_by,
                slug,
            ))
        })
        .collect()
}

/// Locate the one generated region in a node's AGENTS.md (§3.1 item 2).
///
/// `Ok(None)` = no region (an authored-only file `emit` reports needing `init`). Malformed —
/// begin without end, end without begin, or a second begin (two regions or nesting) — is a
/// §5.3 input error (exit 2) naming the file.
///
/// # Errors
///
/// A §5.3 input error for a malformed region, as above.
#[inline]
pub fn find_region(rel_path: &Path, contents: &str) -> Result<Option<Region>> {
    // (name, content_start, begin_line) of an open, not-yet-closed begin marker.
    let mut open: Option<(String, usize, usize)> = None;
    let mut region: Option<Region> = None;
    // Fenced-code state, tracked exactly like the anchor scanner (§2.5): a
    // marker-lookalike inside a ``` fence is literal content, never a real region
    // boundary — otherwise `emit` would overwrite authored bytes between them (§3.1).
    let mut fence: Option<(char, usize)> = None;
    // Inside an HTML comment block nothing is a fence, as in the fence scanner.
    let mut comment = false;
    let mut offset = 0usize;
    // A line keeps its `\n`/`\r\n`: every test below trims trailing whitespace anyway.
    for (index, raw) in contents.split_inclusive('\n').enumerate() {
        let line_no = index.saturating_add(1);
        let line_start = offset;
        offset = offset.saturating_add(raw.len());
        if let Some((fence_char, open_len)) = fence {
            if is_close_fence(raw, fence_char, open_len) {
                fence = None;
            }
            continue;
        }
        if comment {
            comment = !raw.contains(HTML_COMMENT_CLOSE);
            continue;
        }
        if let Some((fence_char, open_len, _)) = open_fence(raw) {
            fence = Some((fence_char, open_len));
            continue;
        }
        // A marker indented past a fence's limit is a nested (list-item) quotation.
        let lead = raw.len().saturating_sub(raw.trim_start().len());
        if lead > MAX_FENCE_INDENT {
            continue;
        }
        let line = raw.trim();
        // A begin marker: the name is the first whitespace token of the annotation, which
        // ends at the FIRST `-->`; `@stele` must be followed by whitespace, so `@steleish`
        // is no marker; bytes after that `-->` are further content (the one-line empty form
        // carries its end marker there).
        let begin = line
            .strip_prefix(REGION_BEGIN_PREFIX)
            .filter(|inner| inner.starts_with(char::is_whitespace))
            .and_then(|inner| inner.split_once(MARKER_CLOSE))
            .map(|(annotation, after)| {
                let name = annotation
                    .split_whitespace()
                    .next()
                    .unwrap_or(REGION_DEFAULT_NAME)
                    .to_owned();
                (name, after)
            });
        if let Some((name, after)) = begin {
            if open.is_some() || region.is_some() {
                return Err(SteleError::input(
                    rel_path,
                    line_no,
                    "a second @stele marker; exactly one generated region per file (§3.1)",
                ));
            }
            if after.trim() == REGION_END_MARKER {
                // The one-line empty form (§3.1/§7): begin immediately followed by end on
                // one line. The region owns no bytes — content_start == content_end sits
                // just past the begin marker, so `emit` reproduces the whole line verbatim.
                let consumed = line.len().saturating_sub(after.len());
                let after_begin = line_start.saturating_add(lead).saturating_add(consumed);
                region = Some(Region {
                    content_end: after_begin,
                    content_start: after_begin,
                    name,
                });
            } else {
                open = Some((name, offset, line_no));
            }
        } else if line == REGION_END_MARKER {
            let Some((name, content_start, _)) = open.take() else {
                return Err(SteleError::input(
                    rel_path,
                    line_no,
                    "an @end marker with no matching @stele (§3.1)",
                ));
            };
            region = Some(Region {
                content_end: line_start,
                content_start,
                name,
            });
        } else if let Some(rest) = line.strip_prefix(HTML_COMMENT_OPEN) {
            // Markers are comments too, so a line is a comment opener only once neither.
            comment = !rest.contains(HTML_COMMENT_CLOSE);
        }
    }
    if let Some((_, _, begin_line)) = open {
        return Err(SteleError::input(
            rel_path,
            begin_line,
            "a @stele marker with no matching @end (§3.1)",
        ));
    }
    Ok(region)
}

/// A closing fence: only the fence character, run length ≥ the opener's, no trailing info.
///
/// `CommonMark`; shared with the markdown anchor scanner (§2.5).
pub(crate) fn is_close_fence(line: &str, fence_char: char, open_len: usize) -> bool {
    let rest = line.trim_start_matches(' ');
    let tail = rest.trim_start_matches(fence_char);
    line.len().saturating_sub(rest.len()) <= MAX_FENCE_INDENT
        && rest.len().saturating_sub(tail.len()) >= open_len
        && tail.trim().is_empty()
}

/// Normalize one edge target to a §2.1 id lexeme ([`node_id`]).
///
/// Maps a `..`-segment, OS-absolute, or out-of-lexeme rejection to a §5.3 input error (exit
/// 2) naming the offending `edges.<field>`. Every edge target is compared against normalized
/// node ids downstream (§4.2 depends/allow) and serialized into the lock, so it MUST be
/// normalized at parse time (§2.1: normalize before ANY comparison).
fn normalize_target(rel_path: &Path, fence_line: usize, field: &str, raw: &str) -> Result<String> {
    node_id(raw).map_err(|message| {
        SteleError::input(rel_path, fence_line, format!("edges.{field}: {message}"))
    })
}

/// If `line` opens a fence, return `(fence_char, run_length, info_language)`.
///
/// The info language is the first whitespace-delimited token after the fence run; per
/// `CommonMark` a backtick fence's info may not itself contain a backtick. Shared with the
/// markdown anchor scanner (§2.5), which masks fenced code before scanning. A leading BOM
/// (U+FEFF, only ever before line 1) is not indentation or content.
pub(crate) fn open_fence(line: &str) -> Option<(char, usize, String)> {
    let line = line.strip_prefix('\u{feff}').unwrap_or(line);
    let rest = line.trim_start_matches(' ');
    if line.len().saturating_sub(rest.len()) > MAX_FENCE_INDENT {
        return None;
    }
    let fence_char = rest.chars().next().filter(|&ch| ch == '`' || ch == '~')?;
    let info_raw = rest.trim_start_matches(fence_char);
    let run = rest.len().saturating_sub(info_raw.len());
    if run < MIN_FENCE_LEN || (fence_char == '`' && info_raw.contains('`')) {
        return None;
    }
    let info = info_raw.split_whitespace().next().unwrap_or("").to_owned();
    Some((fence_char, run, info))
}

/// Parse one AGENTS.md.
///
/// `Ok(None)` = a valid file that declares no node (§3.1: zero `stele` blocks is the
/// plain-AGENTS.md degradation). `Ok(Some)` = the declared node. `Err` = a §5.3 input error
/// with `file:line`.
///
/// `rel_path` is the repo-root-relative path: it seeds both error reporting and the default
/// (directory-derived) node id (§2.1).
///
/// # Errors
///
/// A §5.3 input error (exit 2) for a malformed, misplaced or ill-typed block.
#[inline]
pub fn parse_agents_file(rel_path: &Path, contents: &str) -> Result<Option<Node>> {
    // The fence scanner (§3.1 item 1): CommonMark-flavored, sufficient for AGENTS.md. A run
    // of ≥3 backticks or tildes opens a block; a run of the same character at least as long,
    // with no trailing info, closes it; the bytes between are the body verbatim. An
    // unterminated fence runs to end-of-file. An HTML comment block — a line opening `<!--`
    // — runs to the line holding `-->` (or end-of-file) and holds no fence.
    let fences = {
        let mut fences = Vec::new();
        let mut open: Option<Fence> = None;
        let mut marker = (' ', 0);
        let mut comment = false;
        for (index, line) in contents.lines().enumerate() {
            let line_no = index.saturating_add(1);
            if let Some(fence) = open.as_mut() {
                if is_close_fence(line, marker.0, marker.1) {
                    fence.close_line = line_no;
                    fences.extend(open.take());
                } else {
                    fence.body.push_str(line);
                    fence.body.push('\n');
                }
                continue;
            }
            if comment {
                comment = !line.contains(HTML_COMMENT_CLOSE);
                continue;
            }
            let indented = line.trim_start_matches(' ');
            if line.len().saturating_sub(indented.len()) <= MAX_FENCE_INDENT
                && let Some(rest) = indented.strip_prefix(HTML_COMMENT_OPEN)
            {
                comment = !rest.contains(HTML_COMMENT_CLOSE);
                continue;
            }
            if let Some((fence_char, fence_len, info)) = open_fence(line) {
                marker = (fence_char, fence_len);
                open = Some(Fence {
                    body: String::new(),
                    close_line: 0,
                    info,
                    open_line: line_no,
                });
            }
        }
        let total = contents.lines().count();
        fences.extend(open.map(|fence| Fence {
            close_line: total,
            ..fence
        }));
        fences
    };
    // The authored block must be the FIRST fenced block in the file; two or more `stele`
    // blocks → exit 2 naming both ranges; zero → no node.
    let stele: Vec<&Fence> = fences
        .iter()
        .filter(|fence| fence.info == STELE_INFO)
        .collect();
    let block = match *stele.as_slice() {
        [] => return Ok(None),
        [only] => {
            let first_line = fences
                .first()
                .map_or(only.open_line, |first| first.open_line);
            if first_line != only.open_line {
                return Err(SteleError::input(
                    rel_path,
                    only.open_line,
                    format!(
                        "the stele block must be the first fenced code block in the file; \
                         a fenced block opens earlier at line {first_line} (§3.1)"
                    ),
                ));
            }
            only
        }
        [first, second, ..] => {
            return Err(SteleError::input(
                rel_path,
                first.open_line,
                format!(
                    "two stele blocks in one file: lines {}–{} and {}–{}; exactly one is allowed (§3.1)",
                    first.open_line, first.close_line, second.open_line, second.close_line
                ),
            ));
        }
    };
    let body = &block.body;
    let fence_line = block.open_line;
    let at = |message: String| SteleError::input(rel_path, fence_line, message);

    // The YAML subset (§2.2), held before serde reads the body, since deserializing is where
    // an untrusted block costs: an alias re-expands its anchor at every use, and a deep nest
    // is parsed whole before its type error. No alias, nesting at most DEPTH_MAX deep, and no
    // scalar carries a control character but tab and newline (an escape such as `\e`
    // included), so no authored string reaches a terminal or an emitted file as one. Each
    // refusal is an input error at its line; a syntax error stops the scan and is left to
    // serde's own message.
    let bytes = body.len();
    if bytes > BODY_MAX_BYTES {
        return Err(at(format!(
            "stele block is {bytes} bytes; the ceiling is {BODY_MAX_BYTES} (§2.2)"
        )));
    }
    let mut depth = 0usize;
    if let Some((line, message)) = first_refusal(body, |event| match event {
        Event::Alias => Some("a YAML alias; the stele block allows none (§2.2)".into()),
        Event::Open if depth == DEPTH_MAX => Some(format!(
            "the stele block nests deeper than {DEPTH_MAX} levels (§2.2)"
        )),
        Event::Open => {
            depth = depth.saturating_add(1);
            None
        }
        Event::Close => {
            depth = depth.saturating_sub(1);
            None
        }
        Event::Scalar(text) => String::from_utf8_lossy(text)
            .chars()
            .find(|ch| ch.is_control() && !matches!(ch, '\t' | '\n'))
            .map(|ch| {
                let code = u32::from(ch);
                format!(
                    "control character U+{code:04X}; the block allows tab and newline only (§2.2)"
                )
            }),
    }) {
        return Err(SteleError::input(
            rel_path,
            fence_line.saturating_add(1).saturating_add(line),
            message,
        ));
    }

    let raw: RawBlock = serde_yaml_ng::from_str(body).map_err(|err| {
        // `location()` lines are 1-based within the block body; body line 1 sits at
        // file line `fence_line + 1`, so file_line = fence_line + location.line().
        let line = err
            .location()
            .map_or(fence_line, |loc| fence_line.saturating_add(loc.line()));
        // Strip the crate's block-relative " at line L column C" suffix; the real
        // file position is carried by the error's own file:line.
        let message = err.to_string();
        let message = message.split(" at line ").next().unwrap_or(&message);
        SteleError::input(rel_path, line, message.to_owned())
    })?;

    // Semantic gates serde cannot express (§2.2/§2.4): the purpose ceiling, the hearsay gate
    // (non-empty claim + anchor), and the mandatory `allow` reason. These have no per-field
    // YAML span, so they anchor at the block's fence line (§5.3 permits computing the
    // position from the block start).
    if let Some(count) = raw.purpose.as_ref().map(|purpose| purpose.chars().count())
        && count > PURPOSE_MAX_CHARS
    {
        return Err(at(format!(
            "purpose is {count} characters; the ceiling is {PURPOSE_MAX_CHARS} (§2.2)"
        )));
    }
    for claim in raw.invariants.iter().chain(&raw.hazards) {
        if claim.claim.trim().is_empty() {
            return Err(at("claim text must be non-empty (§2.4)".to_owned()));
        }
        if claim.anchor.trim().is_empty() {
            return Err(at(
                "claim anchor must be non-empty — provenance or it doesn't compile (§2.4 hearsay gate)".to_owned(),
            ));
        }
        if claim
            .enforced_by
            .as_deref()
            .is_some_and(|text| text.trim().is_empty())
        {
            return Err(at("enforced_by must be non-empty (§2.4)".to_owned()));
        }
    }
    for allow in &raw.edges.allow {
        if allow.edge.trim().is_empty() {
            return Err(at(
                "allow entry requires a non-empty edge target (§4.2)".to_owned()
            ));
        }
        if allow.reason.trim().is_empty() {
            return Err(at(
                "allow entry requires a non-empty reason (§4.2)".to_owned()
            ));
        }
    }

    // Lower the validated block into the typed node (§2.1): the id is an explicit `id:`
    // override normalized, else the declaring directory (the AGENTS.md's parent), with the
    // repo root mapping to `/`. It is `/` if and only if the source is the root AGENTS.md —
    // an override can neither rename the root nor claim `/` (exit 2).
    let dir = rel_path.parent().map_or_default(Path::to_string_lossy);
    let id = node_id(
        raw.id
            .as_deref()
            .unwrap_or(if dir.is_empty() { SYSTEM_ID } else { &dir }),
    )
    .and_then(|id| match (dir.is_empty(), id == SYSTEM_ID) {
        (true, false) => Err("the root node's id is always `/`".into()),
        (false, true) => Err("`/` is reserved for the root node".into()),
        _ => Ok(id),
    })
    .map_err(|message| at(format!("id: {message}")))?;
    let invariants = build_claims(rel_path, fence_line, raw.invariants, ClaimKind::Invariant)?;
    let hazards = build_claims(rel_path, fence_line, raw.hazards, ClaimKind::Hazard)?;
    // Two claims whose derived slugs collide → exit 2 naming both (§2.4): slugs are the
    // claim's lock id, so a collision would make the address ambiguous.
    let mut seen: HashMap<&str, &Claim> = HashMap::new();
    for claim in invariants.iter().chain(&hazards) {
        if let Some(prior) = seen.insert(&claim.slug, claim) {
            return Err(at(format!(
                "two claims derive the same slug {:?}: anchors {:?} and {:?} collide (§2.4)",
                claim.slug, prior.anchor, claim.anchor
            )));
        }
    }
    let depends = raw
        .edges
        .depends
        .iter()
        .map(|target| normalize_target(rel_path, fence_line, "depends", target))
        .collect::<Result<Vec<_>>>()?;
    // `decided_by` entries (§2.6) keep the authored order and bytes: each is the token
    // `§ <NNNN>`, never a node id and never normalized — the lock stores what was authored
    // and §4.1 resolves the number against the detected ADR directory. A malformed entry,
    // the pre-0.3.0 ADR-path form included, is a §5.3 input error at the block fence.
    for target in &raw.edges.decided_by {
        let _digits = decision_number(target).map_err(at)?;
    }
    let allow = raw
        .edges
        .allow
        .into_iter()
        .map(|entry| {
            Ok(Allow {
                edge: normalize_target(rel_path, fence_line, "allow.edge", &entry.edge)?,
                reason: entry.reason,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Some(Node {
        kind: raw.kind.into(),
        id,
        purpose: raw.purpose,
        commands: raw.commands,
        invariants,
        hazards,
        edges: Edges {
            depends,
            decided_by: raw.edges.decided_by,
            allow,
        },
        budget: raw.budget,
        source: rel_path.to_path_buf(),
        extracted_imports: Vec::new(),
        contains: Vec::new(),
    }))
}

/// `commands` as a map that refuses a repeated key.
///
/// YAML keys are unique, and a plain `BTreeMap` would silently keep the last — the struct
/// fields' `duplicate field` gate.
fn unique_commands<'de, De: Deserializer<'de>>(
    de: De,
) -> StdResult<BTreeMap<String, String>, De::Error> {
    struct Unique;
    #[expect(
        clippy::missing_trait_methods,
        reason = "serde's other Visitor methods refuse every shape but a map, as wanted"
    )]
    impl<'de> Visitor<'de> for Unique {
        type Value = BTreeMap<String, String>;
        fn expecting(&self, formatter: &mut Formatter<'_>) -> FmtResult {
            formatter.write_str("a map of command names to commands")
        }
        fn visit_map<Map: MapAccess<'de>>(
            self,
            mut map: Map,
        ) -> StdResult<Self::Value, Map::Error> {
            let mut out = BTreeMap::new();
            while let Some((name, command)) = map.next_entry::<String, String>()? {
                if out.insert(name.clone(), command).is_some() {
                    return Err(<Map::Error as DeError>::custom(format!(
                        "duplicate command `{name}`"
                    )));
                }
            }
            Ok(out)
        }
    }
    de.deserialize_map(Unique)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ExitCode;

    fn parse(body: &str) -> Result<Option<Node>> {
        let contents = format!("# node\n\n```stele\n{body}```\n");
        parse_agents_file(Path::new("apps/web/lib/billing/AGENTS.md"), &contents)
    }

    #[test]
    fn derives_and_stores_claim_slugs_on_the_node() {
        let node = parse(
            "kind: component\n\
             invariants:\n  - claim: cap enforced\n    anchor: ※ refund-cap\n\
             hazards:\n  - claim: symbol bound\n    anchor: refund.ex#changeset\n",
        )
        .unwrap()
        .unwrap();
        assert_eq!(node.invariants[0].slug, "refund-cap");
        assert_eq!(node.hazards[0].slug, "changeset");
    }

    #[test]
    fn duplicate_derived_slug_in_one_node_is_exit_2_naming_both() {
        // A landmark and a path#symbol anchor that derive the same slug collide.
        let err = parse(
            "kind: component\n\
             invariants:\n  - claim: a\n    anchor: ※ changeset\n\
             hazards:\n  - claim: b\n    anchor: refund.ex#changeset\n",
        )
        .unwrap_err();
        assert_eq!(err.exit, ExitCode::Input);
        assert!(err.message.contains("※ changeset"), "{}", err.message);
        assert!(
            err.message.contains("refund.ex#changeset"),
            "{}",
            err.message
        );
    }

    #[test]
    fn edge_targets_are_normalized_before_storage() {
        // `./x` and `x/` denote the same node id `x` (§2.1); an unnormalized target would
        // never match the normalized node id it names — the F4 defect.
        let node = parse(
            "kind: component\nedges:\n  depends: [./apps/web, packages/shared/]\n  \
             allow:\n    - edge: apps//worker\n      \
             reason: runtime DI\n",
        )
        .unwrap()
        .unwrap();
        assert_eq!(node.edges.depends, vec!["apps/web", "packages/shared"]);
        assert_eq!(node.edges.allow[0].edge, "apps/worker");
    }

    #[test]
    fn decided_by_keeps_the_authored_decision_token_verbatim() {
        // §2.6: `decided_by` entries are authored tokens, NOT node ids — never
        // normalized, stored byte-for-byte, resolved against the ADR dir by §4.1.
        let node = parse("kind: component\nedges:\n  decided_by: [§ 0007, § 12]\n")
            .unwrap()
            .unwrap();
        assert_eq!(node.edges.decided_by, vec!["§ 0007", "§ 12"]);
    }

    #[test]
    fn decided_by_in_the_old_path_form_is_exit_2_naming_the_glyph_form() {
        let err = parse("kind: component\nedges:\n  decided_by: [adr/0007]\n").unwrap_err();
        assert_eq!(err.exit, ExitCode::Input);
        assert!(err.message.contains("§ <NNNN>"), "{}", err.message);
    }

    #[test]
    fn edge_target_with_parent_segment_is_exit_2_naming_the_field() {
        let err = parse("kind: component\nedges:\n  depends: [../escape]\n").unwrap_err();
        assert_eq!(err.exit, ExitCode::Input);
        assert!(err.message.contains("edges.depends"), "{}", err.message);
        assert!(err.message.contains(".."), "{}", err.message);
    }

    #[test]
    fn absolute_allow_edge_is_exit_2_naming_the_field() {
        let err =
            parse("kind: component\nedges:\n  allow:\n    - edge: /abs/path\n      reason: x\n")
                .unwrap_err();
        assert_eq!(err.exit, ExitCode::Input);
        assert!(err.message.contains("edges.allow.edge"), "{}", err.message);
    }

    // ─── generated-region markers (§3.1 item 2) ──────────────────────────────

    fn region_name(contents: &str) -> Option<String> {
        find_region(Path::new("AGENTS.md"), contents)
            .unwrap()
            .map(|region| region.name)
    }

    #[test]
    fn bare_begin_marker_defaults_to_the_router_region() {
        for eol in ["\n", "\r\n"] {
            let contents = format!("# n{eol}{eol}<!-- @stele -->{eol}body{eol}<!-- @end -->{eol}");
            assert_eq!(region_name(&contents).as_deref(), Some("router"), "{eol:?}");
        }
    }

    #[test]
    fn annotated_begin_marker_takes_its_first_token_as_the_name() {
        assert_eq!(
            region_name(
                "<!-- @stele router · generated · do not hand-edit -->\nbody\n<!-- @end -->\n"
            )
            .as_deref(),
            Some("router")
        );
    }

    #[test]
    fn one_line_empty_region_is_a_region_owning_no_bytes() {
        let contents = "# n\n\n<!-- @stele --><!-- @end -->\n";
        let region = find_region(Path::new("AGENTS.md"), contents)
            .unwrap()
            .expect("one-line region");
        assert_eq!(region.name, "router");
        assert_eq!(region.content_start, region.content_end);
    }

    #[test]
    fn a_fence_inside_an_html_comment_hides_no_region() {
        // As in scan_fences: a commented-out fence opener never swallows the markers below.
        for opener in ["````sh", "~~~"] {
            let contents = format!(
                "<!--\n{opener}\necho old\n-->\n<!-- x -->\n<!-- @stele --><!-- @end -->\n"
            );
            assert_eq!(
                region_name(&contents).as_deref(),
                Some("router"),
                "{opener}"
            );
        }
    }

    #[test]
    fn an_extended_at_stele_word_is_not_a_marker() {
        // `@stele` must be followed by whitespace, so `@steleish` opens no region.
        assert_eq!(region_name("<!-- @steleish -->\nbody\n"), None);
        // Neither a 4-space indent nor a backtick in the info string opens a fence, so
        // the markers after either are real.
        for lookalike in ["    ```", "```x`"] {
            let contents = format!("{lookalike}\n<!-- @stele -->\n<!-- @end -->\n");
            assert_eq!(
                region_name(&contents).as_deref(),
                Some("router"),
                "{lookalike}"
            );
        }
    }

    #[test]
    fn the_pre_0_3_0_markers_are_not_a_region() {
        // The grammar moved (§3.1); an old file simply carries no region, and `emit`
        // reports that with the `@stele` form in its message.
        assert_eq!(
            region_name("<!-- stele:begin router -->\n<!-- stele:end -->\n"),
            None
        );
    }

    #[test]
    fn every_block_gate_is_exit_2_at_its_line() {
        let long = format!("kind: component\npurpose: {}\n", "x".repeat(201));
        let deep = format!(
            "kind: component\npurpose: {}{}\n",
            "[".repeat(64),
            "]".repeat(64)
        );
        let big = format!("kind: component\n#{}\n", "x".repeat(0x0001_0000));
        for (body, line, needle) in [
            ("kind: [\n", 4, "kind"),
            (long.as_str(), 3, "ceiling"),
            (
                "kind: component\ninvariants:\n  - claim: a\n    anchor: ※ Bad_Slug\n",
                3,
                "slug",
            ),
            (
                "kind: component\ninvariants:\n  - claim: ' '\n    anchor: x#y\n",
                3,
                "text",
            ),
            (
                "kind: component\nhazards:\n  - claim: a\n    anchor: ' '\n",
                3,
                "hearsay",
            ),
            (
                "kind: component\nedges:\n  allow:\n    - edge: ' '\n      reason: r\n",
                3,
                "edge",
            ),
            (
                "kind: component\nedges:\n  allow:\n    - edge: x\n      reason: ' '\n",
                3,
                "reason",
            ),
            (
                "kind: component\nedges:\n  decided_by: [§ seven]\n",
                3,
                "§ <NNNN>",
            ),
            (
                "kind: component\ncommands:\n  test: a\n  test: b\n",
                6,
                "duplicate command `test`",
            ),
            (
                "kind: component\ncommands: [x]\n",
                5,
                "a map of command names",
            ),
            ("kind: &k component\npurpose: *k\n", 5, "alias"),
            (deep.as_str(), 5, "nests deeper than 64"),
            ("kind: component\npurpose: \"a\\eb\"\n", 5, "U+001B"),
            (
                "kind: component\nhazards:\n  - claim: \"\\x9b\"\n",
                6,
                "U+009B",
            ),
            (big.as_str(), 3, "ceiling is 65536"),
        ] {
            let err = parse(body).unwrap_err();
            assert_eq!(err.exit, ExitCode::Input, "{body}");
            assert_eq!(err.line, Some(line), "{body}: {err}");
            assert!(err.message.contains(needle), "{body}: {err}");
        }
        // A later stele block is not the authored one: exit 2 naming the earlier fence.
        let err = parse_agents_file(
            Path::new("AGENTS.md"),
            "```sh\nx\n```\n```stele\nkind: system\n```\n",
        )
        .unwrap_err();
        assert_eq!(err.line, Some(4));
        assert!(err.message.contains("line 1"), "{err}");
    }

    /// The subset refuses only what it names: a tab, a block scalar's newlines, CRLF line
    /// ends, a non-control character such as NBSP and quoted `*`/`&` text all parse.
    #[test]
    fn the_yaml_subset_keeps_ordinary_blocks() {
        for body in [
            "kind: component\npurpose: \"a\\tb\"\n",
            "kind: component\npurpose: |\n  one\n  two\n",
            "kind: component\r\npurpose: a\u{a0}b\r\n",
            "kind: component\nhazards:\n  - claim: '*x &y'\n    anchor: x#y\n",
        ] {
            assert!(parse(body).is_ok(), "{body:?}: {:?}", parse(body).err());
        }
        // 63 deep passes the subset; its type error is serde's.
        let nest = format!(
            "kind: component\npurpose: {}{}\n",
            "[".repeat(63),
            "]".repeat(63)
        );
        assert!(!parse(&nest).unwrap_err().message.contains("§2.2"));
    }

    #[test]
    fn a_fence_inside_an_html_comment_is_commented_out() {
        // CommonMark: an HTML comment block runs to the line holding its `-->`, and nothing
        // in it is a fence — a commented-out block is neither a second nor an earlier one.
        let live = "```stele\nkind: system\n```\n";
        for (contents, kind) in [
            (
                format!("<!--\n```stele\nkind: component\n```\n-->\n{live}"),
                Some(NodeKind::System),
            ),
            (
                format!("  <!-- old:\n```sh\necho\n```\n-->\n{live}"),
                Some(NodeKind::System),
            ),
            (format!("<!-- x --> y\n{live}"), Some(NodeKind::System)),
            // Indented four spaces it is a code line, not a comment opener.
            (
                format!("    <!-- example\n\n{live}"),
                Some(NodeKind::System),
            ),
            ("<!--\n```stele\nkind: component\n```\n".to_owned(), None),
        ] {
            let node = parse_agents_file(Path::new("AGENTS.md"), &contents).unwrap();
            assert_eq!(node.map(|n| n.kind), kind, "{contents}");
        }
    }
}
