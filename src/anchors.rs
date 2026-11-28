//! Comment-anchor compilation (SPEC §2.4/§2.5).
//!
//! Two jobs, both tree-sitter-fronted. The scanner walks VCS-tracked files for the two
//! glyph tokens of §2.5 — the landmark glyph, one ASCII space, a slug; the claim glyph,
//! one ASCII space, a `<node-id>/<slug>` address: in a file whose language has a bundled
//! parser, only tokens inside COMMENT nodes count (a token inside a string literal is
//! ignored); in markdown the native comment is the HTML comment, so only tokens inside
//! `<!-- -->` count and fenced code / prose are quotations (§2.5); only a parser-less
//! NON-markdown file falls to a lexical line scan. Symbol resolution binds a
//! `<path>#<symbol>` anchor to a named definition via the same parsers. The language
//! registry maps extensions to grammars; ABI compatibility of core 0.27 against grammars
//! at ABI 14/15 is verified empirically (the parse tests below exercise every bundled
//! grammar).
//!
//! Dogfood discipline in THIS file's own comments: these comments are scanned like any
//! other source, so a glyph token here is only ever written with a PLACEHOLDER payload
//! (`※ <slug>`, `⊨ <node-id>/<slug>`). A placeholder is not a well-formed slug or
//! address, so the §2.5 silent-prose rule ignores it and the engine never declares a
//! landmark by documenting itself.

use crate::emit::CLAUDE_RULE_MARKER;
use crate::model::{
    AnchorData, ClaimAnchor, LANDMARK_ANCHOR_PREFIX, Occurrence, Result, SteleError,
    is_claim_address, is_valid_slug, normalize_id, read_source, read_text,
};
use crate::par::par_map;
use crate::parse::{find_region, is_close_fence, open_fence};
use sha2::{Digest as _, Sha256};
use std::iter::successors;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::str::from_utf8;
use tree_sitter::{Language, Node, Parser, Tree};

/// The two comment-anchor tokens (§2.5): each is its glyph plus the ONE ASCII space
/// that separates it from its payload, so a glyph glued to its following character
/// (`※注意`) never matches. This is the claim glyph's token.
///
/// Distinct glyphs that never collide, and neither is a prefix of the other, so each is
/// scanned independently.
pub(crate) const CLAIM_TOKEN: &str = "⊨ ";
/// Elixir defines functions/modules with macro `call` nodes, not dedicated definition kinds.
///
/// These are the leading identifiers that make a `call` a definition for landmark binding
/// (§4.5; §2.4 trade-off); every other `call` (`use`, `import`, `alias`, `@attr …`) is not a
/// definition and never binds a landmark.
const ELIXIR_DEF_KEYWORDS: [&str; 5] = ["def", "defmacro", "defmacrop", "defmodule", "defp"];
/// Elixir doc/spec attributes a landmark skips on its way to the definition they annotate.
///
/// §4.5: any other `@name value` is a constant the landmark binds by falling back.
const ELIXIR_DOC_ATTRIBUTES: [&str; 7] = [
    "deprecated",
    "doc",
    "impl",
    "moduledoc",
    "since",
    "spec",
    "typedoc",
];
/// The ATX heading marker: 1–6 `#` opening a heading line (§2.4 markdown analogue).
const HEADING_MARK: char = '#';
/// The closing HTML comment delimiter, a markdown comment's end (§2.5).
pub(crate) const HTML_COMMENT_CLOSE: &str = "-->";
/// The opening HTML comment delimiter.
///
/// In markdown the ONLY construct whose anchor tokens are declarations (§2.5
/// "language-native comments"). Tokens in a fenced code block or in prose (inline backticks
/// included) are quotations and are skipped.
pub(crate) const HTML_COMMENT_OPEN: &str = "<!--";
/// The landmark glyph's token, exactly [`LANDMARK_ANCHOR_PREFIX`] — the `anchor:` field quotes it verbatim (§2.4).
const LANDMARK_TOKEN: &str = LANDMARK_ANCHOR_PREFIX;
/// The deepest ATX heading level.
const MAX_HEADING_LEVEL: usize = 6;
/// The tree-sitter field naming a definition node's identifier across the bundled grammars.
///
/// rust/python/js/ts all expose `name`; symbol resolution matches on it.
const NAME_FIELD: &str = "name";
/// The `.stele/` directory prefix excluded from the anchor scan (§2.4 scan scope).
const STELE_DIR_PREFIX: &str = ".stele/";

/// A bundled grammar.
///
/// Extensions map here; a file with no mapping is parser-less and scanned lexically (§2.5
/// fallback).
#[derive(Clone, Copy)]
enum Lang {
    Elixir,
    Javascript,
    Python,
    Rust,
    Tsx,
    Typescript,
}

/// A bound region's §4.5 structural digest plus its human name.
///
/// The name is the region descriptor the freshness finding prints (EXAMPLE 8.4
/// `changeset/2`).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RegionDigest {
    /// The §4.5 structural digest, lowercase-hex sha256.
    pub digest: String,
    /// The region's human name.
    pub name: String,
}

/// The outcome of resolving a `<path>#<symbol>` anchor (§2.4).
///
/// Cardinality MUST be 1; 0 is unresolved and >1 is ambiguous, and §4.1 reports the two
/// differently.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SymbolResolution {
    /// More than one named definition of the symbol in the file.
    Ambiguous,
    /// Exactly one — the 1-based line of its definition.
    Resolved(usize),
    /// Zero: a missing file, a parser-less language, or no matching definition.
    Unresolved,
}

/// The heading text of an ATX heading line (`## Title`), or `None` when `line` is not a heading.
///
/// The opening `#` run (1–6) must be followed by whitespace or end-of-line; a trailing
/// space-preceded `#` run (the optional closing sequence) is stripped.
#[expect(
    clippy::single_call_fn,
    reason = "lazy: only a line outside fences and generated rows is tested for a heading"
)]
fn atx_heading_text(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let rest = trimmed.trim_start_matches(HEADING_MARK);
    let hashes = trimmed.len().saturating_sub(rest.len());
    if hashes == 0 || hashes > MAX_HEADING_LEVEL {
        return None;
    }
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some(rest.trim().trim_end_matches(HEADING_MARK).trim_end())
}

/// Bind a landmark comment at 1-based `line` to its digested region (§4.5).
///
/// The next named definition among the comment's later siblings, else the strictly-enclosing
/// named definition, else the whole file (`root`). Intervening comment, attribute (`#[…]`),
/// decorator, TS overload signature and Elixir doc/spec attribute ([`ELIXIR_DOC_ATTRIBUTES`])
/// siblings are skipped; any other sibling ends the search, so a landmark over a `const`, an
/// `@cap 100` or an `impl` never reaches a later definition, and one over an overload set (a
/// `function_signature`/`method_signature` run, with its `;`) binds its implementation —
/// never past an `abstract` signature. A wrapper sibling — TS/JS `export_statement`, Python
/// `decorated_definition` — binds whole when it wraps a definition, so `export function a`
/// and `@dec def a` digest the modifier or decorator too.
#[expect(
    clippy::single_call_fn,
    reason = "lazy: only a landmark anchor binds through its comment, a symbol anchor never does"
)]
fn bind_landmark<'tree>(root: Node<'tree>, src: &[u8], lang: Lang, line: usize) -> Node<'tree> {
    // The comment node spanning the landmark's 0-based row, which may be a block comment's
    // continuation line; comment nodes are leaves, so the search only descends non-comments.
    let row = line.saturating_sub(1);
    let mut found = None;
    walk(root, |node, _| {
        let comment = node.kind().contains("comment");
        if comment && (node.start_position().row..=node.end_position().row).contains(&row) {
            found = found.or(Some(node));
        }
        !comment && found.is_none()
    });
    let Some(comment) = found else {
        return root;
    };
    let mut next = comment.next_sibling();
    while let Some(node) =
        next.filter(|sibling| !is_definition_node(lang, unwrapped(*sibling), src))
    {
        let kind = unwrapped(node).kind();
        let skipped = ["attribute", "comment", "decorator"]
            .iter()
            .any(|word| kind.contains(word))
            || [";", "function_signature", "method_signature"].contains(&kind)
            || node
                .utf8_text(src)
                .ok()
                .and_then(|text| text.strip_prefix('@'))
                .and_then(|attr| {
                    attr.split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                        .next()
                })
                .is_some_and(|name| ELIXIR_DOC_ATTRIBUTES.contains(&name));
        next = node.next_sibling().filter(|_| skipped);
    }
    next.or_else(|| {
        successors(comment.parent(), Node::parent)
            .find(|ancestor| is_definition_node(lang, *ancestor, src))
    })
    .unwrap_or(root)
}

/// Every named definition of `symbol`, in source order.
///
/// A node whose kind is a definition kind for `lang` and whose `name` field text equals
/// `symbol`. Walks the whole tree (definitions nest).
fn definitions<'tree>(root: Node<'tree>, src: &[u8], lang: Lang, symbol: &str) -> Vec<Node<'tree>> {
    let mut out = Vec::new();
    walk(root, |node, _| {
        if is_definition_kind(lang, node.kind())
            && node
                .child_by_field_name(NAME_FIELD)
                .and_then(|name| name.utf8_text(src).ok())
                == Some(symbol)
        {
            out.push(node);
        }
        true
    });
    out
}

/// The §4.5 structural digest (only) of a resolved claim's bound definition.
///
/// `None` for a parser-less anchored file (§2.4). The stable `build`-time entry point
/// (`stamp_verified`); a thin wrapper over [`region_digest_for_claim`] so the stamped bytes
/// are byte-identical to what freshness later recomputes.
///
/// # Errors
///
/// A §5.3 internal error when the anchored file cannot be read or parsed.
#[inline]
pub fn digest_for_claim(root: &Path, anchor: &str, resolved: &str) -> Result<Option<String>> {
    Ok(region_digest_for_claim(root, anchor, resolved)?.map(|region| region.digest))
}

/// The `name/arity` of an Elixir function def, or the alias of a `defmodule` (§4.5).
///
/// A parenthesized head (`changeset(refund, attrs)`) parses to a nested `call` whose
/// `arguments` child gives the arity; a bare head (`init`) is arity 0.
#[expect(
    clippy::single_call_fn,
    reason = "lazy: only an Elixir definition names itself through its call node"
)]
fn elixir_def_name(call: Node<'_>, src: &[u8]) -> Option<String> {
    let keyword = call.child(0)?.utf8_text(src).ok()?;
    let mut cursor = call.walk();
    let args = call
        .children(&mut cursor)
        .find(|child| child.kind() == "arguments")?;
    let head = args.named_child(0)?;
    if keyword == "defmodule" {
        return head.utf8_text(src).ok().map(str::to_owned);
    }
    if head.kind() == "call" {
        let name = head.child(0)?.utf8_text(src).ok()?;
        let mut head_cursor = head.walk();
        let arity = head
            .children(&mut head_cursor)
            .find(|child| child.kind() == "arguments")
            .map_or(0, |arguments| arguments.named_child_count());
        Some(format!("{name}/{arity}"))
    } else {
        Some(format!("{}/0", head.utf8_text(src).ok()?))
    }
}

/// A path's lowercased extension without the dot, or `None` when it has none.
fn extension(path: &Path) -> Option<String> {
    path.extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
}

/// The 0-based rows `emit` owns in a markdown file (§3.1).
///
/// A node AGENTS.md's generated region, or a whole `emit --claude-rules` file. Rows stay
/// on-disk rows.
fn generated_rows(path: &Path, contents: &str) -> Range<usize> {
    if contents.starts_with(CLAUDE_RULE_MARKER) {
        return 0..usize::MAX;
    }
    let row = |at: usize| {
        contents
            .get(..at)
            .map_or(0, |head| head.matches('\n').count())
    };
    (path.file_name().is_some_and(|name| name == "AGENTS.md"))
        .then(|| find_region(path, contents).ok().flatten())
        .flatten()
        .map_or(0..0, |region| {
            row(region.content_start)..row(region.content_end)
        })
}

/// Whether `node` is a named definition for `lang` (§4.5 binding).
///
/// Elixir's `def`/`defmodule`/… are macro `call` nodes discriminated by their leading
/// identifier ([`ELIXIR_DEF_KEYWORDS`]); every other language reuses the kind-based
/// [`is_definition_kind`] set that symbol resolution scans.
fn is_definition_node(lang: Lang, node: Node<'_>, src: &[u8]) -> bool {
    match lang {
        Lang::Elixir => {
            node.kind() == "call"
                && node
                    .child(0)
                    .filter(|child| child.kind() == "identifier")
                    .and_then(|child| child.utf8_text(src).ok())
                    .is_some_and(|keyword| ELIXIR_DEF_KEYWORDS.contains(&keyword))
        }
        Lang::Javascript | Lang::Python | Lang::Rust | Lang::Tsx | Lang::Typescript => {
            is_definition_kind(lang, node.kind())
        }
    }
}

/// Whether `kind` is a named-definition node for `lang`.
///
/// The node set symbol resolution scans for a matching `name` field (§2.4
/// "function/module/class/etc."). Elixir has none: `def`/`defmodule` are macro calls, so
/// Elixir claims bind via landmark anchors (the EXAMPLE §4 trade-off), never
/// `<path>#<symbol>`.
fn is_definition_kind(lang: Lang, kind: &str) -> bool {
    match lang {
        Lang::Elixir => false,
        Lang::Javascript | Lang::Tsx | Lang::Typescript => matches!(
            kind,
            "abstract_class_declaration"
                | "class_declaration"
                | "enum_declaration"
                | "function_declaration"
                | "generator_function_declaration"
                | "interface_declaration"
                | "method_definition"
                | "type_alias_declaration"
        ),
        Lang::Python => matches!(kind, "class_definition" | "function_definition"),
        Lang::Rust => matches!(
            kind,
            "const_item"
                | "enum_item"
                | "function_item"
                | "macro_definition"
                | "mod_item"
                | "static_item"
                | "struct_item"
                | "trait_item"
                | "type_item"
                | "union_item"
        ),
    }
}

/// The tree-sitter `Language` for a grammar.
///
/// Each grammar crate exposes a `LanguageFn` that `Language::from` wraps.
fn language(lang: Lang) -> Language {
    match lang {
        Lang::Elixir => tree_sitter_elixir::LANGUAGE.into(),
        Lang::Javascript => tree_sitter_javascript::LANGUAGE.into(),
        Lang::Python => tree_sitter_python::LANGUAGE.into(),
        Lang::Rust => tree_sitter_rust::LANGUAGE.into(),
        Lang::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
        Lang::Typescript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
    }
}

/// The grammar for a file extension (lowercased, no dot), or `None` for a parser-less file.
///
/// `.jsx` rides the JavaScript grammar; `.tsx` needs the TSX dialect, `.ts`/`.mts`/`.cts` the
/// plain TypeScript one.
fn lang_for_extension(ext: &str) -> Option<Lang> {
    match ext {
        "cjs" | "js" | "jsx" | "mjs" => Some(Lang::Javascript),
        "ex" | "exs" => Some(Lang::Elixir),
        "py" => Some(Lang::Python),
        "rs" => Some(Lang::Rust),
        "cts" | "mts" | "ts" => Some(Lang::Typescript),
        "tsx" => Some(Lang::Tsx),
        _ => None,
    }
}

/// Parse `contents` with `lang`, mapping a grammar-load or parse failure to a §5.3 internal error.
///
/// Exit 3 — the extractor crashing, never a repo-out-of-spec case.
fn parse(parser: &mut Parser, lang: Lang, contents: &str, file: &str) -> Result<Tree> {
    parser
        .set_language(&language(lang))
        .map_err(|err| SteleError::internal(format!("load grammar for {file}: {err}")))?;
    parser
        .parse(contents, None)
        .ok_or_else(|| SteleError::internal(format!("tree-sitter failed to parse {file}")))
}

/// The §4.5 digest AND region name of a resolved claim's BOUND DEFINITION from the CURRENT
/// working tree.
///
/// `None` when the anchored file's language has no bundled parser (§2.4 — those claims fall
/// to the freshness churn-count path). `resolved` is the claim's `file:line` (the
/// comment/symbol line, §4.5); the digested region is the bound definition, which may sit on
/// a different line.
///
/// Binding (§4.5, EXAMPLE 8.4):
/// - `<path>#<symbol>` → the resolved symbol's definition node.
/// - a landmark anchor (a `※ <slug>` or `⊨ <node-id>/<slug>` comment) → the named definition the
///   comment IMMEDIATELY PRECEDES in source order within its enclosing scope,
///   skipping intervening comment/attribute/doc siblings. If it precedes none, the
///   bound region falls back to the strictly-enclosing named definition, then the
///   whole file.
///
/// # Errors
///
/// A §5.3 internal error when the anchored file cannot be read or parsed.
#[inline]
pub fn region_digest_for_claim(
    root: &Path,
    anchor: &str,
    resolved: &str,
) -> Result<Option<RegionDigest>> {
    // `resolved` is build's `file:line`; a colon-free one (never produced) degrades to line 0.
    let (file, line) = resolved
        .rsplit_once(':')
        .map_or((resolved, 0), |(file, row)| {
            (file, row.parse().unwrap_or(0))
        });
    let path = Path::new(file);
    let Some(lang) = extension(path).as_deref().and_then(lang_for_extension) else {
        return Ok(None);
    };
    // A binary file (a NUL in its first 8 KiB, per `read_source`) has no parse-able region;
    // fall to the §4.5 churn path (`None`), the same treatment a parser-less file gets above.
    let Some(raw) = read_source(&root.join(path), file)? else {
        return Ok(None);
    };
    let contents = String::from_utf8_lossy(&raw);
    let mut parser = Parser::new();
    let tree = parse(&mut parser, lang, &contents, file)?;
    // A landmark line came from `resolved`, so binding never fails here.
    Ok(region_digest_bound(
        tree.root_node(),
        &raw,
        contents.as_bytes(),
        lang,
        anchor,
        Some(line),
        file,
    ))
}

/// Bind `anchor` to its digested region and return its digest + name (§4.5).
///
/// For a landmark anchor, `lm_line` (1-based) locates the landmark comment when known (the
/// working-tree path); when `None` the token is scanned for in `src` (the historical path,
/// a whole-file scan since the blob is not comment-parsed), yielding `None` if it is absent.
/// A `<path>#<symbol>` anchor binds to the symbol's definition, falling back to the whole
/// file. `src` is `raw` decoded lossily; when they differ (non-UTF-8) the digest also covers
/// `raw`, since lossy decoding maps every invalid byte to U+FFFD and a byte swap would
/// otherwise keep the digest.
fn region_digest_bound(
    root_node: Node<'_>,
    raw: &[u8],
    src: &[u8],
    lang: Lang,
    anchor: &str,
    lm_line: Option<usize>,
    file: &str,
) -> Option<RegionDigest> {
    let bound = if let Some(slug) = anchor.strip_prefix(LANDMARK_ANCHOR_PREFIX) {
        let line = lm_line.or_else(|| {
            from_utf8(src)
                .ok()?
                .lines()
                .position(|row| {
                    token_values(row, LANDMARK_TOKEN)
                        .iter()
                        .any(|value| value == slug)
                })
                .map(|index| index.saturating_add(1))
        })?;
        bind_landmark(root_node, src, lang, line)
    } else {
        let symbol = anchor.rsplit('#').next().unwrap_or(anchor);
        definitions(root_node, src, lang, symbol)
            .first()
            .copied()
            .unwrap_or(root_node)
    };
    let serialized = serialize_structure(bound, src);
    let bytes = if src == raw {
        serialized.into_bytes()
    } else {
        [serialized.as_bytes(), raw].concat()
    };
    // The human name of the bound region (§4.5, EXAMPLE 8.4 `changeset/2`): an Elixir
    // `def`/`defmodule` renders `name/arity` or the module alias; every other language's
    // definition renders its `name` field; a whole-file fallback renders the base name.
    let node = unwrapped(bound);
    let name = is_definition_node(lang, node, src)
        .then(|| match lang {
            Lang::Elixir => elixir_def_name(node, src),
            Lang::Javascript | Lang::Python | Lang::Rust | Lang::Tsx | Lang::Typescript => node
                .child_by_field_name(NAME_FIELD)
                .and_then(|ident| ident.utf8_text(src).ok())
                .map(str::to_owned),
        })
        .flatten()
        .unwrap_or_else(|| file.rsplit('/').next().unwrap_or(file).to_owned());
    Some(RegionDigest {
        digest: Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .concat(),
        name,
    })
}

/// The §4.5 digest AND region name of a claim's bound definition against caller-supplied `contents`.
///
/// A historical `git show <sha>:<file>` blob, for the `stele blame`/staling-commit walk
/// (§5.1), raw bytes as on disk. `None` for a parser-less file, an unparseable blob, or a
/// landmark anchor whose token is absent from this version (the region did not yet exist →
/// the digest is treated as divergent).
#[inline]
pub fn region_digest_of_source(anchor: &str, file: &str, raw: &[u8]) -> Option<RegionDigest> {
    let lang = extension(Path::new(file))
        .as_deref()
        .and_then(lang_for_extension)?;
    let contents = String::from_utf8_lossy(raw);
    let mut parser = Parser::new();
    parser.set_language(&language(lang)).ok()?;
    let tree = parser.parse(&*contents, None)?;
    region_digest_bound(
        tree.root_node(),
        raw,
        contents.as_bytes(),
        lang,
        anchor,
        None,
        file,
    )
}

/// Resolve a `<path>#<symbol>` anchor into a markdown file against GitHub-style heading slugs (§2.4).
///
/// The symbol matches a heading whose slug EQUALS it, or begins with it immediately followed
/// by a `-` (so `c1` binds `## C1: …` but not `## C10: …`). Cardinality discipline is
/// identical to tree-sitter resolution — exactly 1 → resolved, 0 → unresolved, ≥2 →
/// ambiguous. A missing file is unresolved (the anchor cannot bind). Lines inside fenced code
/// blocks are never headings.
#[expect(
    clippy::single_call_fn,
    reason = "lazy: only a markdown anchor resolves through headings"
)]
fn resolve_markdown_heading(
    root: &Path,
    path: &Path,
    rel_path: &str,
    symbol: &str,
) -> Result<SymbolResolution> {
    let Some(contents) = read_text(&root.join(path), rel_path)? else {
        return Ok(SymbolResolution::Unresolved);
    };
    // Emit's headings are not candidates, so emit never makes an authored heading ambiguous.
    let generated = generated_rows(path, &contents);
    let mut lines = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    for (index, line) in contents.lines().enumerate() {
        // A `#` line inside a fenced block is code, not a heading (CommonMark).
        let outside = fence.is_none();
        fence = match fence {
            Some((fence_char, open_len)) => {
                (!is_close_fence(line, fence_char, open_len)).then_some((fence_char, open_len))
            }
            None => open_fence(line).map(|(fence_char, open_len, _)| (fence_char, open_len)),
        };
        if outside
            && fence.is_none()
            && !generated.contains(&index)
            && let Some(text) = atx_heading_text(line)
        {
            // The GitHub-style slug: lowercased, punctuation stripped, each run of
            // whitespace or `-` collapsed to a single `-`, leading/trailing `-` trimmed.
            // Alphanumerics (Unicode included) survive; every other character is dropped.
            let mut slug = String::new();
            let mut pending_hyphen = false;
            for ch in text.chars() {
                if ch.is_alphanumeric() {
                    if pending_hyphen && !slug.is_empty() {
                        slug.push('-');
                    }
                    pending_hyphen = false;
                    slug.extend(ch.to_lowercase());
                } else if ch.is_whitespace() || ch == '-' {
                    pending_hyphen = true;
                }
            }
            if slug == symbol
                || slug
                    .strip_prefix(symbol)
                    .is_some_and(|rest| rest.starts_with('-'))
            {
                lines.push(index.saturating_add(1));
            }
        }
    }
    Ok(match *lines.as_slice() {
        [] => SymbolResolution::Unresolved,
        [line] => SymbolResolution::Resolved(line),
        _ => SymbolResolution::Ambiguous,
    })
}

/// Resolve a `<path>#<symbol>` anchor (§2.4) to a named definition's line via tree-sitter.
///
/// A missing file or parser-less language yields `Unresolved` (the anchor cannot bind); a
/// genuine read failure is a §5.3 internal error. A path that is not repo-root-relative
/// (absolute, or with a `..` segment, §2.1) is `Unresolved` before any read, so a lexically
/// escaping anchor cannot probe or digest a file outside the repo. A committed symlink still
/// reads through (proposal:jgeschwendt/stele:symlink-write-escape).
///
/// # Errors
///
/// A §5.3 internal error when the anchored file cannot be read or parsed.
#[inline]
pub fn resolve_symbol(root: &Path, rel_path: &str, symbol: &str) -> Result<SymbolResolution> {
    if normalize_id(rel_path).is_err() {
        return Ok(SymbolResolution::Unresolved);
    }
    let path = Path::new(rel_path);
    let ext = extension(path);
    // Markdown has no tree-sitter named-definition grammar (§2.4), so a `<path>#<symbol>`
    // anchor into a `.md`/`.markdown` file resolves against GitHub-style heading slugs —
    // headings are the definition analogue. This repo's own AGENTS.md depends on it
    // (`research/claims.md#c1`). digest stays null (parser-less →
    // §4.5 churn fallback), same as any other parser-less anchored file.
    if matches!(ext.as_deref(), Some("markdown" | "md")) {
        return resolve_markdown_heading(root, path, rel_path, symbol);
    }
    let Some(lang) = ext.as_deref().and_then(lang_for_extension) else {
        return Ok(SymbolResolution::Unresolved);
    };
    // A binary file (a NUL in its first 8 KiB, per `read_text`) cannot resolve a symbol;
    // the anchor simply does not bind (§2.4), same as a missing file — never a hard read
    // failure.
    let Some(contents) = read_text(&root.join(path), rel_path)? else {
        return Ok(SymbolResolution::Unresolved);
    };
    let mut parser = Parser::new();
    let tree = parse(&mut parser, lang, &contents, rel_path)?;
    Ok(
        match *definitions(tree.root_node(), contents.as_bytes(), lang, symbol).as_slice() {
            [] => SymbolResolution::Unresolved,
            [def] => SymbolResolution::Resolved(def.start_position().row.saturating_add(1)),
            _ => SymbolResolution::Ambiguous,
        },
    )
}

/// Scan every tracked file for comment anchors (§2.4 scan scope).
///
/// `.stele/` is excluded, AGENTS.md files included; `.steleignore`d paths never reach here —
/// they are already gone from `tracked`. A parser-backed file counts tokens only inside
/// comments; a markdown file counts tokens only inside HTML comments (§2.5); only a
/// parser-less non-markdown file falls to a lexical line scan. A token whose payload is not
/// a well-formed slug/address is prose and is silently ignored (§2.5) — a comment carries no
/// exit-2 condition at all.
///
/// # Errors
///
/// A §5.3 internal error when a tracked file cannot be read or parsed.
#[inline]
pub fn scan(root: &Path, tracked: &[PathBuf]) -> Result<AnchorData> {
    // Files scan on every core; merging in file order keeps each slug's occurrences, the
    // claim list and the first error exactly where a serial walk would put them.
    let mut data = AnchorData::default();
    for file in par_map(tracked, |rel| scan_file(root, rel)) {
        let file = file?;
        for (slug, occurrences) in file.landmarks {
            data.landmarks.entry(slug).or_default().extend(occurrences);
        }
        data.claims.extend(file.claims);
    }
    Ok(data)
}

/// One tracked file's anchor tokens (§2.5); `.stele/` and unreadable files yield none.
#[expect(
    clippy::single_call_fn,
    reason = "the per-file callback `scan` hands to `par_map`"
)]
fn scan_file(root: &Path, rel: &Path) -> Result<AnchorData> {
    let mut data = AnchorData::default();
    // The repo-root-relative path as a POSIX string (forward slashes on every platform).
    let file = rel.to_string_lossy().replace('\\', "/");
    if file.starts_with(STELE_DIR_PREFIX) {
        return Ok(data);
    }
    let Some(contents) = read_text(&root.join(rel), &file)? else {
        return Ok(data);
    };
    match extension(rel).as_deref() {
        Some("markdown" | "md") => scan_markdown(&contents, &file, &mut data),
        other => match other.and_then(lang_for_extension) {
            Some(lang) => scan_parsed(&mut Parser::new(), lang, &file, &contents, &mut data)?,
            None => scan_text(&contents, 0, &file, &mut data),
        },
    }
    Ok(data)
}

/// Scan a markdown file for comment anchors (§2.5): only tokens inside `<!-- -->` HTML comments count.
///
/// Fenced code blocks are skipped entirely (a `<!--` inside a fence is literal code, not a
/// comment), and prose outside a comment is never scanned — so the EXAMPLE 8.4 table cell
/// that quotes the landmark token is a quotation, not a declaration. The comment state
/// carries across lines; `scan_text` does the per-fragment recording and payload validation.
#[expect(
    clippy::single_call_fn,
    reason = "lazy: only a markdown file takes the HTML-comment scan"
)]
fn scan_markdown(contents: &str, file: &str, data: &mut AnchorData) {
    let generated = generated_rows(Path::new(file), contents);
    let mut fence: Option<(char, usize)> = None;
    let mut in_comment = false;
    for (row, line) in contents.lines().enumerate() {
        if generated.contains(&row) {
            continue; // emit's copy of authored text quotes, never declares (§3.1)
        }
        if let Some((fence_char, open_len)) = fence {
            // Inside a fenced block: skip every line; the matching closer ends it. A
            // fence is never recognized while inside a comment, so this arm only runs
            // when `in_comment` is false.
            if is_close_fence(line, fence_char, open_len) {
                fence = None;
            }
            continue;
        }
        // A fence opener is only recognized outside a comment (inside a comment the
        // ``` is comment text, not code); the closer is handled above.
        if !in_comment && let Some((fence_char, open_len, _)) = open_fence(line) {
            fence = Some((fence_char, open_len));
            continue;
        }
        in_comment = scan_markdown_line(line, row, in_comment, file, data);
    }
}

/// Scan the portions of one markdown `line` that lie inside an HTML comment.
///
/// Returns whether the line ends still inside a comment (carried to the next line).
/// `in_comment` is the state on entry. Each in-comment fragment is handed to `scan_text` at
/// `row` (0-based) so a token reports its true 1-based file line.
#[expect(
    clippy::single_call_fn,
    reason = "the per-line comment-state machine of `scan_markdown`, a loop with its own state"
)]
fn scan_markdown_line(
    line: &str,
    row: usize,
    mut in_comment: bool,
    file: &str,
    data: &mut AnchorData,
) -> bool {
    let mut rest = line;
    loop {
        if in_comment {
            if let Some((inside, after)) = rest.split_once(HTML_COMMENT_CLOSE) {
                scan_text(inside, row, file, data);
                rest = after;
                in_comment = false;
            } else {
                // Rest of the line is inside the comment; scan it and carry state on.
                scan_text(rest, row, file, data);
                return true;
            }
        } else {
            // A backtick after an odd run of backslashes is escaped: literal, never a span.
            let tick = rest
                .match_indices('`')
                .map(|(at, _)| at)
                .find(|&at| {
                    at.saturating_sub(
                        rest.get(..at)
                            .unwrap_or_default()
                            .trim_end_matches('\\')
                            .len(),
                    )
                    .is_multiple_of(2)
                })
                .unwrap_or(rest.len());
            match rest.split_once(HTML_COMMENT_OPEN) {
                Some((before, after)) if before.len() < tick => {
                    rest = after;
                    in_comment = true;
                }
                _ if tick < rest.len() => {
                    // Past the inline code span the backtick run opens (`CommonMark`: closed
                    // by the next run of the same length); an unclosed run is literal and
                    // only it is skipped.
                    let span = rest.get(tick..).unwrap_or_default();
                    let after = span.trim_start_matches('`');
                    let opener = span.len().saturating_sub(after.len());
                    let mut tail = after;
                    rest = loop {
                        let Some(at) = tail.find('`') else {
                            break after;
                        };
                        let from_tick = tail.get(at..).unwrap_or_default();
                        let past = from_tick.trim_start_matches('`');
                        if from_tick.len().saturating_sub(past.len()) == opener {
                            break past;
                        }
                        tail = past;
                    };
                }
                _ => return false, // rest is prose — skip it.
            }
        }
    }
}

/// Scan one parser-backed file: parse it, then scan the text of every top-level comment node.
///
/// A token in a string literal never enters a comment node, so it is ignored by
/// construction.
#[expect(
    clippy::single_call_fn,
    reason = "lazy: only a file with a bundled grammar is parsed"
)]
fn scan_parsed(
    parser: &mut Parser,
    lang: Lang,
    file: &str,
    contents: &str,
    data: &mut AnchorData,
) -> Result<()> {
    let tree = parse(parser, lang, contents, file)?;
    // A comment never contains another node worth scanning (a nested doc-comment
    // marker would double-count its parent's tokens), so the walk stops at each one.
    walk(tree.root_node(), |node, _| {
        let comment = node.kind().contains("comment");
        if comment && let Ok(text) = node.utf8_text(contents.as_bytes()) {
            scan_text(text, node.start_position().row, file, data);
        }
        !comment
    });
    Ok(())
}

/// Scan a text blob (a comment's text, or a whole parser-less file) line by line.
///
/// Records every anchor token. `base_row` is the 0-based file row of the blob's first line,
/// so a token's reported line is the real file position.
///
/// **Silent non-match (§2.5).** A glyph whose payload is not well-formed is prose and
/// is skipped — never an error, because the landmark glyph is an everyday annotation
/// mark in CJK comments. Well-formed means:
/// - landmark: the payload satisfies the slug lexeme, so `※ <something>:` is prose;
/// - claim: the payload holds at least one `/`, the text after the LAST `/` is a slug,
///   and the text before it is a non-empty normalizable node id — so a `⊨` opening an
///   ordinary English sentence has no slash and is prose.
///
/// Only the `anchor:` FIELD keeps exit 2 on a malformed slug (§2.4, `derive_slug`);
/// a typo'd landmark that a node file references fails referentially instead (§4.1,
/// cardinality 0).
fn scan_text(text: &str, base_row: usize, file: &str, data: &mut AnchorData) {
    for (offset, line) in text.lines().enumerate() {
        let line_no = base_row.saturating_add(offset).saturating_add(1);
        for slug in token_values(line, LANDMARK_TOKEN) {
            if !is_valid_slug(&slug) {
                continue; // prose, not a declaration (§2.5)
            }
            data.landmarks.entry(slug).or_default().push(Occurrence {
                file: file.to_owned(),
                line: line_no,
            });
        }
        for addr in token_values(line, CLAIM_TOKEN) {
            if !is_claim_address(&addr) {
                continue; // prose, not a binding (§2.5)
            }
            data.claims.push(ClaimAnchor {
                addr,
                file: file.to_owned(),
                line: line_no,
            });
        }
    }
}

/// Serialize a bound node's structure (§4.5).
///
/// A pre-order walk emitting `(<kind> …children…)` for interior nodes and
/// `(<kind> <token-text>)` for leaves, over ALL children (named and anonymous, so operators
/// and punctuation count). Comment subtrees are dropped entirely and anonymous
/// whitespace-only leaves are skipped, so the digest is stable across formatting and comment
/// churn yet changes on any token-level semantic edit (flipped constant, reordered guard,
/// changed field list). Formatting whitespace never enters the digest; the same node always
/// yields the same bytes, so the sha256 is reproducible.
#[expect(
    clippy::single_call_fn,
    reason = "the §4.5 serializer, a self-contained walk the digest step feeds to sha256"
)]
fn serialize_structure(bound: Node<'_>, src: &[u8]) -> String {
    let mut out = String::new();
    // Interior nodes still awaiting their `)`: entering a node at `depth` closes every
    // open one at or below it (the walk has left their subtrees).
    let mut open = 0u32;
    walk(bound, |node, depth| {
        for _ in depth..open {
            out.push(')');
        }
        open = depth;
        if node.kind().contains("comment") {
            return false;
        }
        // tree-sitter-rust's scanner spans a whitespace-only raw string's content as
        // empty, so `r" "` serializes whole, as one leaf.
        if node.child_count() > 0 && node.kind() != "raw_string_literal" {
            out.push('(');
            out.push_str(node.kind());
            open = open.saturating_add(1);
            return true;
        }
        let text = node.utf8_text(src).unwrap_or("");
        // A named leaf is token content (a `" "` literal's string body), never formatting.
        if node.is_named() || !text.trim().is_empty() {
            out.push('(');
            out.push_str(node.kind());
            out.push(' ');
            out.push_str(text);
            out.push(')');
        }
        false
    });
    out.push_str(&")".repeat(usize::try_from(open).unwrap_or_default()));
    out
}

/// Every payload following `token` on `line`.
///
/// `token` is the glyph WITH its single trailing ASCII space (§2.5 token shape), so a glyph
/// followed by any other byte — a second space included — never matches; the payload then
/// runs to the next whitespace or end-of-line.
fn token_values(line: &str, token: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut rest = line;
    while let Some((_, after)) = rest.split_once(token) {
        let value: String = after.chars().take_while(|ch| !ch.is_whitespace()).collect();
        if !value.is_empty() {
            values.push(value);
        }
        rest = after;
    }
    values
}

/// The definition a wrapper (`export_statement`, `decorated_definition`, nested) wraps, or `node` itself.
///
/// The wrapper is the digested region, the definition names it.
fn unwrapped(node: Node<'_>) -> Node<'_> {
    ["declaration", "definition"]
        .iter()
        .find_map(|field| node.child_by_field_name(field))
        .map_or(node, unwrapped)
}

/// Depth-first, pre-order walk of `root`'s subtree on one cursor.
///
/// Iterative, so nesting depth costs no stack and a pathologically nested file cannot
/// overflow it. `visit` gets each node and its depth below `root`, and returns whether to
/// descend into it. The depth is counted here: `TreeCursor::depth` rescans the cursor stack,
/// which is quadratic over a deep tree.
pub(crate) fn walk<'tree>(root: Node<'tree>, mut visit: impl FnMut(Node<'tree>, u32) -> bool) {
    let mut cursor = root.walk();
    let mut depth = 0u32;
    loop {
        if visit(cursor.node(), depth) && cursor.goto_first_child() {
            depth = depth.saturating_add(1);
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
            depth = depth.saturating_sub(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ExitCode;
    use std::fs::{File, create_dir_all, write};
    use std::io::Write as _;

    /// Scan a single in-memory file of the given name, returning the anchor index.
    #[expect(
        clippy::unwrap_in_result,
        reason = "a test helper: a fixture write that fails is a failed test"
    )]
    fn scan_one(name: &str, contents: &str) -> Result<AnchorData> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        if let Some(parent) = path.parent() {
            create_dir_all(parent).unwrap();
        }
        let mut file = File::create(&path).unwrap();
        file.write_all(contents.as_bytes()).unwrap();
        scan(dir.path(), &[PathBuf::from(name)])
    }

    // ─── comment-vs-string discrimination (§2.4) ──────────────────────────────

    #[test]
    fn rust_token_in_comment_counts_but_in_string_does_not() {
        let src = "// ※ real-one\n\
                   fn f() { let _ = \"※ fake-one\"; }\n";
        let data = scan_one("src/lib.rs", src).unwrap();
        assert!(
            data.landmarks.contains_key("real-one"),
            "comment token missed"
        );
        assert!(
            !data.landmarks.contains_key("fake-one"),
            "string-literal token wrongly counted"
        );
    }

    #[test]
    fn python_token_in_comment_counts_but_in_string_does_not() {
        let src = "# ※ py-real\n\
                   x = \"※ py-fake\"\n";
        let data = scan_one("app.py", src).unwrap();
        assert!(data.landmarks.contains_key("py-real"));
        assert!(!data.landmarks.contains_key("py-fake"));
    }

    #[test]
    fn elixir_token_in_comment_counts_but_in_heredoc_does_not() {
        let src = "defmodule M do\n\
                   \x20 # ※ ex-real\n\
                   \x20 @moduledoc \"\"\"\n\
                   \x20 ※ ex-fake\n\
                   \x20 \"\"\"\n\
                   end\n";
        let data = scan_one("lib/m.ex", src).unwrap();
        assert!(data.landmarks.contains_key("ex-real"));
        assert!(!data.landmarks.contains_key("ex-fake"));
    }

    #[test]
    fn parserless_markdown_falls_to_lexical_scan() {
        // No bundled parser for .md: every line counts, comment framing irrelevant.
        let data = scan_one("NOTES.md", "text\n<!-- ※ doc-mark -->\n").unwrap();
        let occ = &data.landmarks["doc-mark"];
        assert_eq!(occ.len(), 1);
        assert_eq!(occ[0].line, 2);
    }

    // ─── markdown comment discipline (§2.5 0.8) ───────────────────────────────

    #[test]
    fn markdown_html_comment_token_is_scanned() {
        let data = scan_one("doc.md", "prose\n<!-- ※ doc-mark -->\ntail\n").unwrap();
        let occ = &data.landmarks["doc-mark"];
        assert_eq!(occ.len(), 1);
        assert_eq!(occ[0].line, 2);
    }

    #[test]
    fn markdown_fenced_code_token_is_skipped() {
        // A a landmark token inside a fenced block is a quotation, not a declaration.
        let src = "text\n```\n<!-- ※ fenced-fake -->\n※ bare-fake\n```\n";
        let data = scan_one("doc.md", src).unwrap();
        assert!(data.landmarks.is_empty(), "fenced token wrongly counted");
    }

    #[test]
    fn markdown_prose_token_is_skipped() {
        // Prose outside any HTML comment — including inline backticks — is a quotation.
        let src = "See `※ prose-fake` and ※ bare-fake here.\n";
        let data = scan_one("doc.md", src).unwrap();
        assert!(data.landmarks.is_empty(), "prose token wrongly counted");
    }

    #[test]
    fn markdown_example_217_table_cell_is_not_a_false_positive() {
        // The EXAMPLE.md:217-style quoted string in a prose table cell must NOT declare a
        // landmark (the pre-0.8 lexical-scan false positive this rule closes).
        let src = "| 4 | `rg -n \"※ refund-cap\"` → jump to refund.ex:18 | code |\n";
        let data = scan_one("EXAMPLE.md", src).unwrap();
        assert!(
            !data.landmarks.contains_key("refund-cap"),
            "quoted table-cell token wrongly counted as a declaration"
        );
    }

    #[test]
    fn markdown_multiline_html_comment_scans_interior() {
        // A token on a continuation line of a multi-line HTML comment still counts.
        let src = "text\n<!--\n※ multi-mark\n-->\n";
        let data = scan_one("doc.md", src).unwrap();
        let occ = &data.landmarks["multi-mark"];
        assert_eq!(occ.len(), 1);
        assert_eq!(occ[0].line, 3);
    }

    // ─── silent non-match (§2.5) ──────────────────────────────────────────────

    #[test]
    fn malformed_landmark_slug_is_prose_not_an_error() {
        // Pre-0.3.0 this was exit 2; §2.5 now makes a non-matching glyph silent.
        let data = scan_one("src/lib.rs", "fn f() {}\n// ※ Bad_Slug\n").unwrap();
        assert!(data.landmarks.is_empty(), "{:?}", data.landmarks);
    }

    #[test]
    fn malformed_claim_tail_slug_is_prose_not_an_error() {
        let data = scan_one("src/lib.rs", "// ⊨ node/Bad_Slug\n").unwrap();
        assert!(data.claims.is_empty());
    }

    #[test]
    fn cjk_annotation_mark_and_glyph_prose_are_silent() {
        // The landmark glyph is an everyday CJK annotation mark, and the claim glyph
        // opens ordinary prose; neither declares anything (§2.5).
        let src = "# ※ 注意: hot path\n\
                   # ※ note: retry twice\n\
                   # ⊨ is the models glyph\n\
                   # ※注意\n\
                   x = 1\n";
        let data = scan_one("app.py", src).unwrap();
        assert!(data.landmarks.is_empty(), "{:?}", data.landmarks);
        assert!(data.claims.is_empty(), "{:?}", data.claims);
    }

    #[test]
    fn glyph_needs_exactly_one_space_before_its_payload() {
        // Two spaces is not the §2.5 token shape, and neither is a glued payload.
        let data = scan_one("src/lib.rs", "// ※  two-spaces\n// ※glued\n").unwrap();
        assert!(data.landmarks.is_empty(), "{:?}", data.landmarks);
    }

    #[test]
    fn claim_payload_without_a_slash_is_prose() {
        let data = scan_one("src/lib.rs", "// ⊨ is\n").unwrap();
        assert!(data.claims.is_empty());
    }

    #[test]
    fn claim_payload_with_a_node_id_and_slug_binds() {
        let data = scan_one("src/lib.rs", "// ⊨ billing/refund-cap\n").unwrap();
        assert_eq!(data.claims.len(), 1);
        assert_eq!(data.claims[0].addr, "billing/refund-cap");
    }

    // ─── winner determinism (§3.2) ────────────────────────────────────────────

    #[test]
    fn winner_is_the_lexicographically_smallest_file_line() {
        let mut data = AnchorData::default();
        let _previous = data.landmarks.insert(
            "dup".to_owned(),
            vec![
                Occurrence {
                    file: "b.rs".to_owned(),
                    line: 1,
                },
                Occurrence {
                    file: "a.rs".to_owned(),
                    line: 9,
                },
                Occurrence {
                    file: "a.rs".to_owned(),
                    line: 4,
                },
            ],
        );
        let winner = data.winner("dup").unwrap();
        // a.rs < b.rs on file first, then line 4 < 9 within a.rs.
        assert_eq!((winner.file.as_str(), winner.line), ("a.rs", 4));
        assert!(data.winner("absent").is_none());
    }

    // ─── path#symbol resolution 0/1/many (§2.4) ───────────────────────────────

    #[test]
    fn symbol_resolution_counts_zero_one_and_many() {
        let dir = tempfile::tempdir().unwrap();
        // Two `foo` definitions (redefinition is legal syntax), one `bar`, no `baz`.
        write(
            dir.path().join("m.py"),
            "def foo():\n    pass\ndef foo():\n    pass\ndef bar():\n    pass\n",
        )
        .unwrap();
        assert_eq!(
            resolve_symbol(dir.path(), "m.py", "bar").unwrap(),
            SymbolResolution::Resolved(5),
        );
        assert_eq!(
            resolve_symbol(dir.path(), "m.py", "foo").unwrap(),
            SymbolResolution::Ambiguous,
        );
        assert_eq!(
            resolve_symbol(dir.path(), "m.py", "baz").unwrap(),
            SymbolResolution::Unresolved,
        );
        // Every other grammar; Elixir defines by macro call, a parser-less file not at all.
        for (file, src, want) in [
            ("m.js", "function bar() {}\n", SymbolResolution::Resolved(1)),
            ("m.tsx", "class bar {}\n", SymbolResolution::Resolved(1)),
            ("m.ex", "def bar, do: 1\n", SymbolResolution::Unresolved),
            ("m.txt", "bar\n", SymbolResolution::Unresolved),
        ] {
            write(dir.path().join(file), src).unwrap();
            assert_eq!(
                resolve_symbol(dir.path(), file, "bar").unwrap(),
                want,
                "{file}"
            );
        }
    }

    #[test]
    fn symbol_resolution_on_missing_file_is_unresolved() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_symbol(dir.path(), "gone.rs", "whatever").unwrap(),
            SymbolResolution::Unresolved,
        );
        // A path the OS refuses to read is a §5.3 internal error, never a silent skip.
        let long = format!("{}.rs", "a".repeat(300));
        assert_eq!(
            resolve_symbol(dir.path(), &long, "x").unwrap_err().exit,
            ExitCode::Internal
        );
    }

    // ─── markdown heading-slug resolution 0/1/many (§2.4) ─────────────────────

    /// A ledger like this repo's `research/claims.md`: `c1` must bind the `## C1: …`
    /// heading and NOT any of the `## C10`/`## C11` headings whose slugs merely share
    /// the `c1` prefix without the hyphen boundary.
    fn md_ledger(dir: &Path) {
        write(
            dir.join("claims.md"),
            "# Claims ledger\n\
             ## C1: AGENTS.md is the cross-vendor standard\n\
             body\n\
             ## C10: some other claim entirely\n\
             ## C11: yet another\n\
             ## Decision log\n\
             #c99 is no heading\n",
        )
        .unwrap();
    }

    #[test]
    fn markdown_symbol_resolves_on_prefix_boundary_not_c10() {
        let dir = tempfile::tempdir().unwrap();
        md_ledger(dir.path());
        // `c1` matches `## C1: …` (line 2) on the hyphen boundary, not `## C10`/`## C11`.
        assert_eq!(
            resolve_symbol(dir.path(), "claims.md", "c1").unwrap(),
            SymbolResolution::Resolved(2),
        );
        // `c10` matches only its own heading (line 4) — exact prefix, still cardinality 1.
        assert_eq!(
            resolve_symbol(dir.path(), "claims.md", "c10").unwrap(),
            SymbolResolution::Resolved(4),
        );
    }

    #[test]
    fn markdown_symbol_resolves_exact_slug() {
        let dir = tempfile::tempdir().unwrap();
        md_ledger(dir.path());
        // `decision-log` equals the slug of `## Decision log` (line 6).
        assert_eq!(
            resolve_symbol(dir.path(), "claims.md", "decision-log").unwrap(),
            SymbolResolution::Resolved(6),
        );
    }

    #[test]
    fn markdown_symbol_absent_is_unresolved() {
        let dir = tempfile::tempdir().unwrap();
        md_ledger(dir.path());
        assert_eq!(
            resolve_symbol(dir.path(), "claims.md", "c99").unwrap(),
            SymbolResolution::Unresolved,
        );
    }

    #[test]
    fn markdown_symbol_with_two_matching_headings_is_ambiguous() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path().join("dup.md"), "## Setup\n## Setup steps\n").unwrap();
        // Both slugs (`setup`, `setup-steps`) match `setup` — exact and prefix-boundary.
        assert_eq!(
            resolve_symbol(dir.path(), "dup.md", "setup").unwrap(),
            SymbolResolution::Ambiguous,
        );
    }

    #[test]
    fn markdown_heading_inside_a_fence_is_code_not_a_heading() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path().join("g.md"),
            "## Setup\n```sh\n# setup db\n```\n",
        )
        .unwrap();
        assert_eq!(
            resolve_symbol(dir.path(), "g.md", "setup").unwrap(),
            SymbolResolution::Resolved(1),
        );
    }
}
