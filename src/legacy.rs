//! The pre-0.3.0 notation and the `stele migrate` rewrite (SPEC §5.1).
//!
//! One grammar ships (§2.5); this module is the ONLY place the retired one is spelled,
//! so nothing else in the engine can accidentally speak it. [`rewrite`] is pure — it
//! takes a file's bytes and a [`SourceKind`] and returns the migrated bytes, or `None`
//! when the file already reads as glyph notation (the idempotence §5.3 requires).
//!
//! Scoping mirrors the scanner that compiled the old grammar, so a migration never
//! changes what a token MEANS:
//!
//! - **markdown** ([`SourceKind::Markdown`]/[`SourceKind::Node`]) — comment tokens are
//!   rewritten only inside HTML comments (§2.5: in markdown the native comment is
//!   `<!-- -->`; a token in a fence or in prose is a quotation and stays one).
//! - **node files** ([`SourceKind::Node`], an `AGENTS.md`) — additionally the authored
//!   block's `anchor:`/`decided_by:` fields (inside the FIRST ```` ```stele ```` fence,
//!   rewritten textually so comments and key order survive byte-for-byte) and the §3.1
//!   region markers outside every fence.
//! - **everything else** ([`SourceKind::Code`]) — a lexical per-line rewrite. The old
//!   scanner counted tokens only inside comment NODES, so a token in a string literal
//!   was never a declaration; rewriting it anyway is harmless (a glyph in a string
//!   literal is not a declaration either) and cannot MISS a comment the way a
//!   re-parse of a file with syntax errors could.
//!
//! Backtick discipline in this file's own comments, and the reason it now matters twice:
//! a retired token is always written with a backtick glued immediately after it, so
//! neither the §2.5 scanner nor THIS rewrite (which self-hosts over stele's own sources)
//! reads the engine's prose as notation. Test fixtures build the retired tokens from the
//! constants below rather than spelling them, for the same reason.

use crate::anchors;
use crate::model::{DECISION_PREFIX, LANDMARK_ANCHOR_PREFIX};
use crate::parse::{
    MARKER_CLOSE, REGION_BEGIN_PREFIX, REGION_DEFAULT_NAME, REGION_END_MARKER, STELE_INFO,
    is_close_fence, open_fence,
};

// ─── the retired notation (pre-0.3.0) ────────────────────────────────────────

/// The retired landmark comment token, replaced by `※` (§2.5).
pub const LANDMARK_TOKEN: &str = "stele:landmark";
/// The retired claim comment token, replaced by `⊨` (§2.5).
pub const CLAIM_TOKEN: &str = "stele:claim";
/// The retired `anchor:` landmark prefix, replaced by `※ ` (§2.4).
pub const ANCHOR_PREFIX: &str = "lm:";
/// The retired generated-region opening marker prefix, replaced by `<!-- @stele` (§3.1).
pub const REGION_BEGIN: &str = "<!-- stele:begin";
/// The retired generated-region closing marker, replaced by `<!-- @end -->` (§3.1).
pub const REGION_END: &str = "<!-- stele:end -->";

/// The `anchor:` key whose value carries a landmark reference (§2.2).
const ANCHOR_KEY: &str = "anchor:";
/// The `decided_by:` key whose entries carry ADR references (§2.6).
const DECIDED_BY_KEY: &str = "decided_by:";

// ─── the rewrite (§5.1) ──────────────────────────────────────────────────────

/// How a file in `migrate`'s scan scope is read (§5.1). The kind decides which of the
/// three notation slots can appear in it; see the module docs for the scoping rationale.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SourceKind {
    /// Any file with no bundled markdown handling: a lexical per-line token rewrite.
    Code,
    /// Markdown that is not a node file: HTML-comment tokens only.
    Markdown,
    /// A node file (`AGENTS.md`): HTML-comment tokens, the authored block's fields, and
    /// the §3.1 region markers.
    Node,
}

/// Rewrite `contents` from the pre-0.3.0 notation to the glyph notation (§2.5/§5.1),
/// or `None` when nothing changed — the idempotence a second `stele migrate` relies on.
#[inline]
#[must_use]
pub fn rewrite(kind: SourceKind, contents: &str) -> Option<String> {
    let out = match kind {
        // every line token-rewritten lexically; `split_inclusive` preserves each line's
        // own terminator (and a missing final newline) byte-for-byte
        SourceKind::Code => {
            let mut lexed = String::with_capacity(contents.len());
            for raw in contents.split_inclusive('\n') {
                let (line, eol) = split_eol(raw);
                lexed.push_str(&rewrite_tokens(line));
                lexed.push_str(eol);
            }
            lexed
        }
        SourceKind::Markdown => rewrite_markdown(contents, false),
        SourceKind::Node => rewrite_markdown(contents, true),
    };
    (out != contents).then_some(out)
}

/// A markdown file, with `node` selecting the extra node-file slots (block fields and
/// region markers). Fence state and HTML-comment state are tracked exactly as the §2.5
/// scanner tracks them, so the two agree on what is a declaration.
fn rewrite_markdown(contents: &str, node: bool) -> String {
    let mut out = String::with_capacity(contents.len());
    let mut fence: Option<(char, usize)> = None;
    let mut in_comment = false;
    let mut in_block = false;
    let mut block_seen = false;
    let mut in_decided_list = false;

    for raw in contents.split_inclusive('\n') {
        let (line, eol) = split_eol(raw);
        let rewritten = if let Some((fence_char, open_len)) = fence {
            if is_close_fence(line, fence_char, open_len) {
                fence = None;
                in_block = false;
                in_decided_list = false;
                line.to_owned()
            } else if in_block {
                rewrite_block_line(line, &mut in_decided_list)
            } else {
                line.to_owned()
            }
        } else if !in_comment && let Some((fence_char, open_len, info)) = open_fence(line) {
            fence = Some((fence_char, open_len));
            if node && info == STELE_INFO && !block_seen {
                block_seen = true;
                in_block = true;
            }
            line.to_owned()
        } else {
            let markers = if node && !in_comment {
                rewrite_region_markers(line)
            } else {
                line.to_owned()
            };
            rewrite_comment_spans(&markers, &mut in_comment)
        };
        out.push_str(&rewritten);
        out.push_str(eol);
    }
    out
}

/// Split a `split_inclusive('\n')` chunk into its content and its line terminator
/// (`"\n"`, `"\r\n"`, or `""` at an unterminated end of file).
fn split_eol(raw: &str) -> (&str, &str) {
    raw.strip_suffix('\n').map_or((raw, ""), |body| {
        body.strip_suffix('\r')
            .map_or((body, "\n"), |bare| (bare, "\r\n"))
    })
}

// ─── comment tokens (§2.5) ───────────────────────────────────────────────────

/// Rewrite every retired comment token in one fragment (a line, or the in-comment part
/// of one). A token is the retired literal followed by at least one space/tab and a
/// non-empty payload — the old grammar's own rule, so exactly what the old scanner
/// counted is what moves. The retired literal AND its following whitespace run collapse
/// to `glyph + one ASCII space`: §2.5 fixes the token shape at one space, so a
/// `stele:landmark`-plus-three-spaces line must not migrate into silent prose. Every
/// other byte on the fragment is preserved.
fn rewrite_tokens(fragment: &str) -> String {
    const TOKENS: [(&str, &str); 2] = [
        (LANDMARK_TOKEN, LANDMARK_ANCHOR_PREFIX),
        (CLAIM_TOKEN, anchors::CLAIM_TOKEN),
    ];
    let mut out = String::with_capacity(fragment.len());
    let mut rest = fragment;
    while !rest.is_empty() {
        let hit = TOKENS
            .iter()
            .find(|pair| rest.starts_with(pair.0))
            .and_then(|pair| {
                let after = rest.get(pair.0.len()..).unwrap_or_default();
                let payload = after.trim_start_matches([' ', '\t']);
                let spaces = after.len().saturating_sub(payload.len());
                let has_payload = payload.chars().next().is_some_and(|ch| !ch.is_whitespace());
                (spaces > 0 && has_payload).then_some((pair.0.len().saturating_add(spaces), pair.1))
            });
        if let Some((consumed, glyph)) = hit {
            out.push_str(glyph);
            rest = rest.get(consumed..).unwrap_or_default();
        } else {
            let ch = rest.chars().next().unwrap_or_default();
            out.push(ch);
            rest = rest.get(ch.len_utf8()..).unwrap_or_default();
        }
    }
    out
}

/// Rewrite the parts of one markdown line that lie inside an HTML comment, carrying the
/// open/closed state to the next line. Bytes outside a comment are copied verbatim — a
/// token in prose or in a fence was never a declaration and must not become one.
#[expect(
    clippy::single_call_fn,
    reason = "the per-line step of the markdown walk, reached only outside a fence"
)]
fn rewrite_comment_spans(line: &str, in_comment: &mut bool) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    loop {
        if *in_comment {
            if let Some(close) = rest.find(anchors::HTML_COMMENT_CLOSE) {
                let (inside, tail) = rest.split_at_checked(close).unwrap_or_default();
                out.push_str(&rewrite_tokens(inside));
                out.push_str(anchors::HTML_COMMENT_CLOSE);
                rest = tail
                    .get(anchors::HTML_COMMENT_CLOSE.len()..)
                    .unwrap_or_default();
                *in_comment = false;
            } else {
                out.push_str(&rewrite_tokens(rest));
                return out;
            }
        } else {
            if let Some(open) = rest.find(anchors::HTML_COMMENT_OPEN) {
                let consumed = open.saturating_add(anchors::HTML_COMMENT_OPEN.len());
                let (head, tail) = rest.split_at_checked(consumed).unwrap_or_default();
                out.push_str(head);
                rest = tail;
                *in_comment = true;
            } else {
                out.push_str(rest);
                return out;
            }
        }
    }
}

// ─── region markers (§3.1 item 2) ────────────────────────────────────────────

/// Rewrite the retired region markers on one line. The closing marker maps straight to
/// `<!-- @end -->`; the opening marker keeps its name and annotation, except that a bare
/// `router` — the default name (§3.1) — drops to `<!-- @stele -->`. An annotation always
/// survives verbatim, `router` included, so the root's `· generated … · do not hand-edit`
/// note is never silently deleted. Bytes before the marker (indentation) and after its
/// first `-->` (the one-line empty form's closer) are preserved. Like the region parser,
/// a marker must open its line — and a closer be all of it, or all after the opener — so
/// one quoted mid-line in prose stays a quotation.
#[expect(
    clippy::single_call_fn,
    reason = "reached only for node files outside an HTML comment, a lazy step of the walk"
)]
fn rewrite_region_markers(line: &str) -> String {
    let closer = |rest: &str| {
        if rest.trim() == REGION_END {
            rest.replace(REGION_END, REGION_END_MARKER)
        } else {
            rest.to_owned()
        }
    };
    let (indent, body) = line.split_at(line.len().saturating_sub(line.trim_start().len()));
    let Some(after) = body.strip_prefix(REGION_BEGIN) else {
        return closer(line);
    };
    if !after.starts_with([' ', '\t']) {
        return line.to_owned();
    }
    let Some(close) = after.find(MARKER_CLOSE) else {
        return line.to_owned();
    };
    let (inside, tail) = after.split_at_checked(close).unwrap_or_default();
    let inner = inside.trim();
    let (name, annotation) = inner
        .split_once(char::is_whitespace)
        .map_or((inner, ""), |(word, note)| (word, note.trim()));
    let name = if name.is_empty() {
        REGION_DEFAULT_NAME
    } else {
        name
    };
    let marker = match (name == REGION_DEFAULT_NAME, annotation.is_empty()) {
        (true, true) => format!("{REGION_BEGIN_PREFIX} {MARKER_CLOSE}"),
        (_, true) => format!("{REGION_BEGIN_PREFIX} {name} {MARKER_CLOSE}"),
        (_, false) => format!("{REGION_BEGIN_PREFIX} {name} {annotation} {MARKER_CLOSE}"),
    };
    format!(
        "{indent}{marker}{}",
        closer(tail.get(MARKER_CLOSE.len()..).unwrap_or_default())
    )
}

// ─── authored block fields (§2.2/§2.6) ───────────────────────────────────────

/// Rewrite one line inside the authored ```` ```stele ```` block: an `anchor:` whose value
/// is a retired `lm:` landmark reference, or a `decided_by:` entry in either YAML list
/// form. The rewrite is textual — never a YAML re-serialization — so comments, quoting
/// style, and key order survive byte-for-byte (§5.1). `in_list` carries the block-list
/// state (`decided_by:` with its entries on following `- ` lines) across calls.
#[expect(
    clippy::single_call_fn,
    reason = "reached only for lines inside the authored block, a lazy step of the walk"
)]
fn rewrite_block_line(line: &str, in_list: &mut bool) -> String {
    let indent = line.len().saturating_sub(line.trim_start().len());
    let (head, trimmed) = line.split_at(indent);

    if *in_list {
        if trimmed.is_empty() || trimmed.starts_with('#') {
            return line.to_owned();
        }
        if let Some(item) = trimmed.strip_prefix('-')
            && item.starts_with([' ', '\t'])
        {
            return format!("{head}-{}", rewrite_decision_entry(item));
        }
        *in_list = false;
    }

    if let Some(value) = trimmed.strip_prefix(DECIDED_BY_KEY) {
        let flow = uncommented(value);
        if flow.trim().is_empty() {
            *in_list = true;
            return line.to_owned();
        }
        if let (Some(open), Some(close)) = (flow.find('['), flow.rfind(']'))
            && open < close
        {
            let entries: Vec<String> = value
                .get(open.saturating_add(1)..close)
                .unwrap_or_default()
                .split(',')
                .map(rewrite_decision_entry)
                .collect();
            return format!(
                "{head}{DECIDED_BY_KEY}{}[{}]{}",
                value.get(..open).unwrap_or_default(),
                entries.join(","),
                value.get(close.saturating_add(1)..).unwrap_or_default()
            );
        }
        return format!("{head}{DECIDED_BY_KEY}{}", rewrite_decision_entry(value));
    }

    rewrite_anchor_line(head, trimmed).unwrap_or_else(|| line.to_owned())
}

/// Rewrite `anchor: lm:<slug>` to `anchor: ※ <slug>` (§2.4), preserving indentation, an
/// optional `- ` list marker, the spacing after the colon, any quoting, and any trailing
/// text. `None` when the line is not an `anchor:` field or its value is not a retired
/// landmark reference (a `path#symbol` anchor is untouched).
#[expect(
    clippy::single_call_fn,
    reason = "the lazy tail of rewrite_block_line, reached only when no decided_by key matched"
)]
fn rewrite_anchor_line(head: &str, trimmed: &str) -> Option<String> {
    let mut key_head = head.to_owned();
    let mut rest = trimmed;
    if let Some(item) = rest.strip_prefix('-')
        && item.starts_with([' ', '\t'])
    {
        let spaces = item.len().saturating_sub(item.trim_start().len());
        let (marker, tail) = rest
            .split_at_checked(spaces.saturating_add(1))
            .unwrap_or_default();
        key_head.push_str(marker);
        rest = tail;
    }
    let value = rest.strip_prefix(ANCHOR_KEY)?;
    let (gap, payload) = value.split_at(value.len().saturating_sub(value.trim_start().len()));
    if gap.is_empty() {
        return None;
    }
    let token_end = payload.find(char::is_whitespace).unwrap_or(payload.len());
    let (token, tail) = payload.split_at(token_end);
    let (quote, body) = split_quotes(token);
    let slug = body.strip_prefix(ANCHOR_PREFIX)?;
    let migrated = requote(quote, &format!("{LANDMARK_ANCHOR_PREFIX}{slug}"));
    Some(format!("{key_head}{ANCHOR_KEY}{gap}{migrated}{tail}"))
}

/// Rewrite one `decided_by` entry in place, preserving the whitespace around it. A
/// retired entry is the ADR directory (whatever it is — `adr/`, `doc/adr/`, `docs/adr/`)
/// plus the record's number; the number is kept verbatim so the zero padding still
/// matches the filename (§2.6). Anything else — an already-migrated `§ <NNNN>` included
/// — is returned untouched, which is what makes a second run a no-op.
fn rewrite_decision_entry(raw: &str) -> String {
    let kept = uncommented(raw).trim_end();
    let (lead, core) = kept.split_at(kept.len().saturating_sub(kept.trim_start().len()));
    let (quote, body) = split_quotes(core);
    let Some((dir, number)) = body.rsplit_once('/') else {
        return raw.to_owned();
    };
    if dir.is_empty() || number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return raw.to_owned();
    }
    if !dir
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"._-/".contains(&byte))
    {
        return raw.to_owned();
    }
    let migrated = requote(quote, &format!("{DECISION_PREFIX}{number}"));
    format!(
        "{lead}{migrated}{}",
        raw.get(kept.len()..).unwrap_or_default()
    )
}

/// `value` up to its trailing YAML comment — a `#` after whitespace — so a comment
/// neither hides a value nor lends it brackets; the caller keeps the comment's bytes.
fn uncommented(value: &str) -> &str {
    value
        .match_indices('#')
        .filter_map(|(at, _)| value.get(..at))
        .find(|before| before.ends_with([' ', '\t']))
        .unwrap_or(value)
}

/// Split a fully-quoted scalar into its quote character and its body; an unquoted (or
/// half-quoted) scalar comes back as `(None, scalar)`.
fn split_quotes(scalar: &str) -> (Option<char>, &str) {
    let mut chars = scalar.chars();
    match chars.next() {
        Some(quote @ ('"' | '\'')) if scalar.len() > 1 && scalar.ends_with(quote) => (
            Some(quote),
            scalar
                .get(quote.len_utf8()..scalar.len().saturating_sub(quote.len_utf8()))
                .unwrap_or_default(),
        ),
        _ => (None, scalar),
    }
}

/// Restore the quoting [`split_quotes`] removed.
fn requote(quote: Option<char>, body: &str) -> String {
    quote.map_or_else(|| body.to_owned(), |mark| format!("{mark}{body}{mark}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The retired tokens are never spelled literally in this repo's sources (module
    /// docs): `migrate` self-hosts over them, and a literal followed by a space is a
    /// token it would rewrite. Fixtures build them from the constants instead.
    fn landmark(slug: &str) -> String {
        format!("{LANDMARK_TOKEN} {slug}")
    }

    fn code(contents: &str) -> String {
        rewrite(SourceKind::Code, contents).unwrap_or_else(|| contents.to_owned())
    }

    fn node(contents: &str) -> String {
        rewrite(SourceKind::Node, contents).unwrap_or_else(|| contents.to_owned())
    }

    // ─── comment tokens (§2.5) ───────────────────────────────────────────────

    #[test]
    fn code_tokens_become_glyphs_and_keep_the_rest_of_the_line() {
        let src = format!(
            "  # {} — the cap\n  # {CLAIM_TOKEN} billing/refund-cap\n",
            landmark("refund-cap")
        );
        assert_eq!(
            code(&src),
            "  # ※ refund-cap — the cap\n  # ⊨ billing/refund-cap\n"
        );
    }

    #[test]
    fn a_widened_token_gap_collapses_to_the_one_space_shape() {
        let src = format!("// {LANDMARK_TOKEN}   refund-cap\n");
        assert_eq!(code(&src), "// ※ refund-cap\n");
    }

    #[test]
    fn a_token_with_no_payload_is_not_a_token() {
        let src = format!("// {LANDMARK_TOKEN}\n// {LANDMARK_TOKEN}`\n");
        assert!(rewrite(SourceKind::Code, &src).is_none(), "{}", code(&src));
    }

    #[test]
    fn crlf_and_a_missing_final_newline_survive() {
        let src = format!("// {}\r\n// {}", landmark("a"), landmark("b"));
        assert_eq!(code(&src), "// ※ a\r\n// ※ b");
    }

    #[test]
    fn already_glyph_notation_is_a_no_op() {
        assert!(rewrite(SourceKind::Code, "// ※ refund-cap\n").is_none());
    }

    // ─── markdown scoping (§2.5) ─────────────────────────────────────────────

    #[test]
    fn markdown_rewrites_inside_html_comments_only() {
        let src = format!(
            "quoting `{}` in prose\n\n```\n# {}\n```\n\n<!-- {} -->\n",
            LANDMARK_TOKEN,
            landmark("fenced"),
            landmark("declared")
        );
        let out = rewrite(SourceKind::Markdown, &src).expect("the comment token migrates");
        assert!(
            out.contains(&format!("`{LANDMARK_TOKEN}` in prose")),
            "{out}"
        );
        assert!(
            out.contains(&format!("# {}\n", landmark("fenced"))),
            "{out}"
        );
        assert!(out.contains("<!-- ※ declared -->"), "{out}");
    }

    #[test]
    fn markdown_multiline_comment_interior_migrates() {
        let src = format!("text\n<!--\n{}\n-->\n", landmark("multi"));
        let out = rewrite(SourceKind::Markdown, &src).expect("migrated");
        assert_eq!(out, "text\n<!--\n※ multi\n-->\n");
    }

    // ─── region markers (§3.1 item 2) ────────────────────────────────────────

    #[test]
    fn a_bare_router_region_drops_its_name() {
        let src = format!("{REGION_BEGIN} router -->\n{REGION_END}\n");
        assert_eq!(node(&src), "<!-- @stele -->\n<!-- @end -->\n");
    }

    #[test]
    fn a_nameless_region_is_the_router_region() {
        let src = format!("{REGION_BEGIN} -->\n{REGION_END}\n");
        assert_eq!(node(&src), "<!-- @stele -->\n<!-- @end -->\n");
    }

    #[test]
    fn a_router_annotation_survives_verbatim() {
        let src = format!("{REGION_BEGIN} router · generated · do not hand-edit -->\n");
        assert_eq!(
            node(&src),
            "<!-- @stele router · generated · do not hand-edit -->\n"
        );
    }

    #[test]
    fn a_non_router_name_is_kept() {
        let src = format!("{REGION_BEGIN} index -->\n");
        assert_eq!(node(&src), "<!-- @stele index -->\n");
    }

    #[test]
    fn the_one_line_empty_form_migrates_whole() {
        let src = format!("{REGION_BEGIN} router -->{REGION_END}\n");
        assert_eq!(node(&src), "<!-- @stele --><!-- @end -->\n");
    }

    #[test]
    fn a_region_marker_inside_a_fence_is_quoted_code() {
        // So are a glued word, a marker with no `-->`, and markers quoted mid-line in prose.
        for src in [
            format!("```markdown\n{REGION_BEGIN} router -->\n```\n"),
            format!("{REGION_BEGIN}ish -->\n{REGION_BEGIN} router\n"),
            format!("closed with `{REGION_END}`; opened by `{REGION_BEGIN} router -->`.\n"),
        ] {
            assert!(rewrite(SourceKind::Node, &src).is_none(), "{}", node(&src));
        }
    }

    // ─── authored block fields (§2.2/§2.6) ───────────────────────────────────

    #[test]
    fn an_anchor_field_takes_the_landmark_glyph() {
        let src = "```stele\ninvariants:\n  - claim: x\n    anchor: lm:refund-cap\n```\n";
        assert!(node(src).contains("anchor: ※ refund-cap"), "{}", node(src));
    }

    #[test]
    fn a_symbol_anchor_is_untouched() {
        // As is an `anchor:` glued to its value.
        for anchor in ["anchor: money.ts#Money", "anchor:lm:refund-cap"] {
            let src = format!("```stele\ninvariants:\n  - claim: x\n    {anchor}\n```\n");
            assert!(rewrite(SourceKind::Node, &src).is_none(), "{anchor}");
        }
    }

    #[test]
    fn a_quoted_anchor_keeps_its_quotes() {
        let out = node("```stele\ninvariants:\n  - claim: x\n    anchor: \"lm:refund-cap\"\n```\n");
        assert!(out.contains("anchor: \"※ refund-cap\""), "{out}");
    }

    #[test]
    fn decided_by_flow_entries_take_the_decision_glyph() {
        // The flow list, and a bare scalar.
        for (value, want) in [
            ("[adr/0007, docs/adr/0012]", "[§ 0007, § 0012]"),
            ("adr/0007", "§ 0007"),
        ] {
            let out = node(&format!("```stele\nedges:\n  decided_by: {value}\n```\n"));
            assert!(out.contains(&format!("decided_by: {want}\n")), "{out}");
        }
    }

    #[test]
    fn decided_by_block_entries_take_the_decision_glyph() {
        let src = "```stele\nedges:\n  decided_by:\n    - doc/adr/0007\n\n    - adr/0012\n  allow: []\n```\n";
        let out = node(src);
        assert!(out.contains("    - § 0007\n\n    - § 0012\n"), "{out}");
        assert!(out.contains("  allow: []"), "{out}");
    }

    #[test]
    fn a_block_list_ends_at_the_next_key() {
        // `- packages/shared` under a later `depends:` must never be read as a decision.
        let src = "```stele\nedges:\n  decided_by:\n    - adr/0007\n  depends:\n    - apps/web/0001\n```\n";
        let out = node(src);
        assert!(out.contains("    - § 0007\n"), "{out}");
        assert!(out.contains("    - apps/web/0001\n"), "{out}");
    }

    #[test]
    fn an_already_migrated_decision_is_untouched() {
        // Nor is an entry missing its directory, its number, or with a non-path directory.
        let src = "```stele\nedges:\n  decided_by: [§ 0007, /0007, adr/x, a b/0007]\n```\n";
        assert!(rewrite(SourceKind::Node, src).is_none());
    }

    #[test]
    fn block_fields_are_rewritten_only_in_the_stele_block() {
        let src = "```yaml\nanchor: lm:not-a-node\n```\n\n```stele\nkind: system\n```\n";
        assert!(rewrite(SourceKind::Node, src).is_none(), "{}", node(src));
    }

    #[test]
    fn a_comment_in_the_block_survives_the_field_rewrite() {
        // On the flow list, a bare scalar, the block-list key, and a block entry.
        for (value, want) in [
            (" [adr/0007] # [x] cents", " [§ 0007] # [x] cents"),
            (" adr/0007 # c", " § 0007 # c"),
            (
                "  # note\n    # aside\n    - adr/0007  # the money ADR",
                "  # note\n    # aside\n    - § 0007  # the money ADR",
            ),
        ] {
            let out = node(&format!("```stele\nedges:\n  decided_by:{value}\n```\n"));
            assert!(out.contains(&format!("decided_by:{want}\n")), "{out}");
        }
    }
}
