//! Budget (§4.4): the `claude`/`codex`/`node` size profiles.
//!
//! Also the bundled tokenizer, largest-contributor segmentation, and the render's number
//! formatting.

use super::{Context, Finding};
use crate::config::AssertionClass;
use crate::emit;
use crate::model::{Node, Result, SYSTEM_ID};
use crate::parse::{
    self, MARKER_CLOSE, REGION_BEGIN_PREFIX, REGION_DEFAULT_NAME, REGION_END_MARKER, STELE_INFO,
};
use std::mem;
use std::sync::OnceLock;

/// Bytes per KiB, the §4.4 `codex` cap unit.
const BYTES_PER_KIB: usize = 1024;
/// Thousands-grouping width for the §4.4 token render (`1,410 tokens`).
const THOUSANDS_GROUP: usize = 3;

/// The budget class (§4.4): three profiles over materialized AGENTS.md content.
///
/// Each finding is tagged with its profile (the class stays `budget` for
/// `--only`/`disable`). `claude` counts the root's always-loaded set in TOKENS against
/// `budget.claude_root`; `codex` counts the worst root→leaf concatenation chain in BYTES
/// against `budget.codex_cap`; `node` counts each declared-budget node's own file in
/// TOKENS. Emission order (claude, codex, node) leaves a clean `codex`+`node` pair when
/// the root fits its `claude_root` ceiling, as in EXAMPLE 8.5.
#[expect(
    clippy::single_call_fn,
    reason = "the class entry the dispatcher in mod.rs calls"
)]
pub(super) fn budget(ctx: &Context<'_>) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();

    // `claude` profile: the root node's always-loaded set — the root AGENTS.md alone,
    // since the root has no ancestors — counted in TOKENS against `budget.claude_root`
    // (default 2000). The set generalizes to a node's file plus its ancestors' (§4.4), but
    // the ceiling is calibrated for the root. A graph with no root AGENTS.md has none.
    let ceiling = usize::try_from(ctx.config.budget.claude_root).unwrap_or(usize::MAX);
    for root in ctx.graph.nodes.iter().filter(|node| node.id == SYSTEM_ID) {
        let tokens = count_tokens(&emit::materialized_content(ctx.source_root, root)?);
        if tokens > ceiling {
            findings.push(
                Finding::error(
                    AssertionClass::Budget,
                    Some(root.id.clone()),
                    format!(
                        "always-loaded set for {} renders {} tokens > claude_root {}",
                        root.id,
                        fmt_thousands(tokens),
                        fmt_thousands(ceiling),
                    ),
                )
                .profile("claude"),
            );
        }
    }

    // `codex` profile: for every node the root→node concatenation chain, counted in BYTES
    // against `budget.codex_cap` (default 32768, key `project_doc_max_bytes` in the
    // message). Reports the single WORST overflowing chain — its leaf id and size in KiB
    // to one decimal (EXAMPLE 8.5 `34.1 KiB`).
    let cap = usize::try_from(ctx.config.budget.codex_cap).unwrap_or(usize::MAX);
    let mut worst: Option<(&Node, usize)> = None;
    for node in &ctx.graph.nodes {
        let chain = emit::chain_files(ctx.tracked, node);
        let bytes = emit::chain_content(ctx.source_root, &chain)?.len();
        if bytes > cap && worst.is_none_or(|(_, worst_bytes)| bytes > worst_bytes) {
            worst = Some((node, bytes));
        }
    }
    if let Some((leaf, bytes)) = worst {
        findings.push(
            Finding::error(
                AssertionClass::Budget,
                Some(leaf.id.clone()),
                format!(
                    "root chain {} → {} > {} default cap (project_doc_max_bytes) — \
                     Codex truncates the overflow (vendor docs report silent)",
                    leaf.id,
                    fmt_kib_tenths(bytes),
                    fmt_kib_cap(cap),
                ),
            )
            .profile("codex"),
        );
    }

    // `node` profile: every node with a declared `budget` whose own materialized file
    // exceeds it (in TOKENS). Names the largest contributing block — the authored `stele`
    // block, a generated region, or a free-prose section (named by its first heading),
    // whichever holds the most tokens (EXAMPLE 8.5).
    for node in &ctx.graph.nodes {
        let Some(limit) = node
            .budget
            .map(|declared| usize::try_from(declared).unwrap_or(usize::MAX))
        else {
            continue;
        };
        let content = emit::materialized_content(ctx.source_root, node)?;
        let tokens = count_tokens(&content);
        if tokens <= limit {
            continue;
        }
        let mut finding = Finding::error(
            AssertionClass::Budget,
            Some(node.id.clone()),
            format!(
                "{} renders {} tokens > declared budget {}",
                node.id,
                fmt_thousands(tokens),
                fmt_thousands(limit),
            ),
        )
        .profile("node");
        if let Some((descriptor, block_tokens)) = segments(&content)
            .into_iter()
            .map(|(descriptor, text)| (descriptor, count_tokens(&text)))
            .max_by_key(|&(_, block_tokens)| block_tokens)
        {
            finding = finding.detail(format!(
                "largest contributor: {descriptor} ({} tokens)",
                fmt_thousands(block_tokens)
            ));
        }
        findings.push(finding);
    }
    Ok(findings)
}

/// The bundled cl100k_base-class tokenizer (§4.4), built once and reused.
///
/// Its identity is folded into the lock version (`lock::LOCK_VERSION`), so a swap is a
/// visible bump. Decoding the vocab costs ~20 ms, so `check` warms it on a thread beside
/// the graph build.
#[expect(
    clippy::expect_used,
    reason = "the bundled vocab is compile-time data: failing to decode is a broken build, not an input"
)]
pub fn tokenizer() -> &'static tiktoken_rs::CoreBPE {
    static TOKENIZER: OnceLock<tiktoken_rs::CoreBPE> = OnceLock::new();
    TOKENIZER.get_or_init(|| tiktoken_rs::cl100k_base().expect("bundled cl100k vocab decodes"))
}

/// Token count of `text` under the bundled tokenizer (§4.4).
///
/// `encode_ordinary` never interprets special-token strings, so arbitrary doc content
/// counts deterministically.
fn count_tokens(text: &str) -> usize {
    tokenizer().encode_ordinary(text).len()
}

/// Split a materialized AGENTS.md into its §4.4 budget segments in document order.
///
/// The authored `stele` fenced block, each generated `@stele`…`@end` region, and each
/// free-prose span between them. Each segment is `(descriptor, text)`. An unterminated
/// fence or region runs to the last line; a region's name is optional (§3.1 item 2),
/// defaulting to `router`, and a single-line `@stele`…`@end` region closes on its own line.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the unit test below calls it directly"
    )
)]
fn segments(content: &str) -> Vec<(String, String)> {
    let lines: Vec<&str> = content.lines().collect();
    let mut rest = lines.as_slice();
    let mut segs: Vec<(String, String)> = Vec::new();
    let mut prose = String::new();
    while let Some((&first, tail)) = rest.split_first() {
        // the block's descriptor and its line count from `first`, when `first` opens one
        let block = parse::open_fence(first)
            .filter(|fence| fence.2 == STELE_INFO)
            .map(|(fence_char, fence_len, _)| {
                (
                    "authored stele block".to_owned(),
                    tail.iter()
                        .position(|line| parse::is_close_fence(line, fence_char, fence_len))
                        .map_or(rest.len(), |close| close.saturating_add(2)),
                )
            })
            .or_else(|| {
                first.split(REGION_BEGIN_PREFIX).nth(1).map(|after| {
                    let name = after
                        .split(MARKER_CLOSE)
                        .next()
                        .unwrap_or_default()
                        .split_whitespace()
                        .next()
                        .unwrap_or(REGION_DEFAULT_NAME);
                    (
                        format!("generated {name} region"),
                        rest.iter()
                            .position(|line| line.contains(REGION_END_MARKER))
                            .map_or(rest.len(), |end| end.saturating_add(1)),
                    )
                })
            });
        if let Some((descriptor, len)) = block {
            flush_prose(&mut prose, &mut segs);
            let (taken, after) = rest.split_at_checked(len).unwrap_or_default();
            // exact bytes are immaterial: this feeds only the relative token sizing
            segs.push((descriptor, format!("{}\n", taken.join("\n"))));
            rest = after;
        } else {
            prose.push_str(first);
            prose.push('\n');
            rest = tail;
        }
    }
    flush_prose(&mut prose, &mut segs);
    segs
}

/// Emit the accumulated free-prose span as a segment (named by its first heading, §4.4)
/// and reset the buffer; a blank-only span contributes nothing.
fn flush_prose(prose: &mut String, segs: &mut Vec<(String, String)>) {
    if prose.trim().is_empty() {
        prose.clear();
        return;
    }
    // the first ATX heading line (leading `#`), trimmed (EXAMPLE 8.5 `"## Style notes"`)
    let descriptor = prose
        .lines()
        .map(str::trim_start)
        .find(|line| line.starts_with('#'))
        .map_or_else(
            || "unmanaged prose block (untitled)".to_owned(),
            |line| format!("unmanaged prose block \"{}\"", line.trim()),
        );
    segs.push((descriptor, mem::take(prose)));
}

/// A count with `,` thousands separators (EXAMPLE 8.5 `1,410 tokens`).
fn fmt_thousands(count: usize) -> String {
    let digits = count.to_string();
    let len = digits.len();
    let mut out = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && len.saturating_sub(index).is_multiple_of(THOUSANDS_GROUP) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// A byte size in KiB to one decimal (EXAMPLE 8.5 `34.1 KiB`) — the overflowing size.
#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    clippy::float_arithmetic,
    reason = "one-decimal KiB render; a byte count is far below f64's exact integer range"
)]
fn fmt_kib_tenths(bytes: usize) -> String {
    format!("{:.1} KiB", bytes as f64 / BYTES_PER_KIB as f64)
}

/// The `codex` cap in KiB (EXAMPLE 8.5 `32 KiB`): whole KiB render as an integer, a
/// non-whole configured cap to one decimal.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the unit test below calls it directly"
    )
)]
fn fmt_kib_cap(bytes: usize) -> String {
    if bytes.is_multiple_of(BYTES_PER_KIB) {
        format!("{} KiB", bytes.div_euclid(BYTES_PER_KIB))
    } else {
        fmt_kib_tenths(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// §4.4 render edges: a heading-less prose span is `(untitled)`; a nameless region is
    /// `router`; a line the §3.1 scanner rejects as a fence (indent 4, a 2-run, a backtick
    /// in a backtick fence's info) is prose, never the authored block; a non-whole KiB cap
    /// keeps one decimal.
    #[test]
    fn budget_segments_and_cap_render() {
        let content = "plain\n    ```stele\n``stele\n```stele `\n<!-- @stele -->\n<!-- @end -->\n";
        let names: Vec<String> = segments(content)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(
            names,
            [
                "unmanaged prose block (untitled)",
                "generated router region"
            ]
        );
        assert_eq!(fmt_kib_cap(1536), "1.5 KiB");
    }
}
