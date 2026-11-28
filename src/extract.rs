//! Code-truth extraction and import-edge derivation (SPEC §2.3 `imports`, §4.2
//! territory attribution, §9 implementation notes).
//!
//! One [`Extractor`] per language, dispatched by file extension, turns a
//! VCS-tracked source tree into raw file→file references, then a single driver
//! ([`extract_imports`]) maps each endpoint to its owning node via the §4.2
//! territory index and records a node→node edge only when the two owners differ
//! (a same-node reference is not a boundary crossing). Resolution binds INTERNAL
//! boundaries only: a reference that resolves to no tracked file (stdlib, an
//! external hex/npm/cargo/pypi package) is silently ignored — the signature
//! governs the repo's own nodes, and `allow:` covers the honest remainder (§4.2).
//!
//! Each language resolves references its own way: Elixir binds a module reference
//! to the file whose `defmodule` declares it; TS/JS resolves relative import
//! specifiers by path-probing and bare specifiers against tracked `package.json`
//! `name` fields; Rust maps a `use`/`extern crate` head segment to the workspace
//! member (a tracked `Cargo.toml` `[package].name`) that owns it; Python maps a
//! dotted module to the tracked file that would define it.

use crate::anchors::walk;
use crate::model::{ImportRef, Result, SteleError, Territory, read_text};
use crate::par::par_map;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use tree_sitter::{Language, Node, Parser};

/// A walker's `(key, 0-based row)` output, the input [`file_refs`] resolves.
type Keys = Vec<(String, usize)>;

/// A tracked `Cargo.toml`'s `[package]` name (§9).
#[derive(Deserialize)]
struct CargoPackage {
    name: String,
}

/// A tracked `Cargo.toml`'s `[package]` (§9). Unknown fields are ignored.
#[derive(Deserialize)]
struct CargoToml {
    package: Option<CargoPackage>,
}

/// The tracked-file view every extractor reads: repo root, the sorted POSIX path
/// list, and a membership set for O(1) resolution probes.
struct Ctx<'root> {
    files: Vec<String>,
    root: &'root Path,
    tracked: HashSet<String>,
}

/// Elixir extraction (§9): a module reference — an `alias` node anywhere in the
/// tree, covering `alias`/`import`/`use`/`require` directive targets and every
/// fully-qualified call receiver — resolves against the project's
/// `defmodule`-name → file map. `def`/`defmodule` are macro calls, so this is
/// tree-sitter over `call`/`alias` nodes, not a definition-kind scan.
struct Elixir;

/// The result of import extraction (§2.3/§4.2).
///
/// The per-node de-duplicated target ids that feed `extracted.imports` in the lock, plus
/// the per-edge reference occurrences the structural class (§4.2) prints as violation
/// locations. The occurrences are in-memory only — the lock never carries them.
#[derive(Debug)]
#[non_exhaustive]
pub struct Extraction {
    /// Each `(from node id, to node id)` cross-node edge → its contributing
    /// reference occurrences, sorted and de-duplicated.
    pub edges: BTreeMap<(String, String), Vec<ImportRef>>,
    /// Each node id → the sorted, de-duplicated ids of the OTHER nodes it imports.
    pub per_node: BTreeMap<String, Vec<String>>,
}

/// A raw reference: the importing file drew a dependency on the defining file,
/// both repo-root-relative POSIX paths, plus the 1-based line the reference sits on
/// and that line's trimmed source text (§4.2 structural locations). Node attribution
/// happens in the driver.
struct FileRef {
    from: String,
    line: usize,
    text: String,
    to: String,
}

/// A workspace package: its declared name, its directory, and its resolved main
/// file (when `package.json` names one that a probe binds to a tracked file).
struct Package {
    dir: String,
    main: Option<String>,
    name: String,
}

/// A tracked `package.json` `name` field and its resolved main file (§9 workspace
/// map). Unknown fields are ignored — only `name`/`main` steer resolution.
#[derive(Deserialize)]
struct PackageJson {
    main: Option<String>,
    name: Option<String>,
}

/// Python extraction (§9): a dotted module from an `import a.b.c` or
/// `from a.b import x` resolves against the tracked-file map (`a/b/c.py` →
/// `a.b.c`, `a/b/__init__.py` → `a.b`). Relative imports (`from . import x`) carry
/// no dotted module and are left to `allow:`.
struct Python;

/// Rust extraction (§9): the head segment of a `use` path or an `extern crate`
/// name is resolved against the workspace-member map (tracked `Cargo.toml`
/// `[package].name`, hyphens folded to underscores to match the code identifier).
/// `crate`/`self`/`super` are intra-crate and never cross a node boundary.
struct RustLang;

/// TS/JS extraction (§9): `import`/`export … from` sources and string-literal
/// `require(…)`/dynamic `import(…)` calls and TS `import x = require(…)` are resolved
/// either by relative path-probing (`./x`, `../x` against `.ts/.tsx/.js/.jsx/.cjs/.mjs/
/// .mts/.cts` and `index.*`, a `NodeNext` `./y.js` also naming `y.ts`) or, for a bare
/// specifier, against the workspace package-name map built from tracked `package.json`
/// `name` fields.
struct TsJs;

/// One language's extraction: tracked sources of its kind → raw file→file
/// references. Registry dispatch is by file extension, internal to each impl.
trait Extractor {
    /// Every `(importing_file, defining_file)` reference this language contributes,
    /// resolved to tracked files (unresolvable references dropped, §4.2).
    fn extract(&self, ctx: &Ctx<'_>) -> Result<Vec<FileRef>>;
}

impl Ctx<'_> {
    fn is_tracked(&self, rel: &str) -> bool {
        self.tracked.contains(rel)
    }

    /// Read a tracked source (lossy UTF-8), or `None` when binary or untracked
    /// ([`read_text`] — parity with the anchor scan, §2.4).
    fn read(&self, rel: &str) -> Result<Option<String>> {
        read_text(&self.root.join(rel), rel)
    }

    /// Tracked files whose lowercased extension is one of `exts` (no dot), in the
    /// sorted order `tracked` arrived — deterministic iteration for every build.
    fn with_ext<'ctx>(&'ctx self, exts: &'ctx [&'ctx str]) -> impl Iterator<Item = &'ctx String> {
        self.files
            .iter()
            .filter(move |file| ext_of(file).is_some_and(|ext| exts.contains(&ext.as_str())))
    }

    /// Tracked files whose basename equals `name` (e.g. `Cargo.toml`,
    /// `package.json`), sorted.
    fn with_name<'ctx>(&'ctx self, name: &'ctx str) -> impl Iterator<Item = &'ctx String> {
        self.files.iter().filter(move |file| basename(file) == name)
    }
}

impl Extractor for Elixir {
    fn extract(&self, ctx: &Ctx<'_>) -> Result<Vec<FileRef>> {
        const EXTS: [&str; 2] = ["ex", "exs"];
        let elixir = |_: &str| tree_sitter_elixir::LANGUAGE.into();
        // First pass: the module→file map from each `defmodule`. First declarer wins
        // (files arrive sorted), so the later ones are inserted first and overwritten.
        // Second pass: resolve every module reference against it.
        let modules: BTreeMap<String, String> =
            file_refs(ctx, &EXTS, elixir, collect_defmodules, &|_, name| {
                Some(name.into())
            })?
            .into_iter()
            .rev()
            .map(|def| (def.to, def.from))
            .collect();
        file_refs(ctx, &EXTS, elixir, collect_module_refs, &|_, alias| {
            modules.get(alias).cloned()
        })
    }
}

impl Extractor for Python {
    fn extract(&self, ctx: &Ctx<'_>) -> Result<Vec<FileRef>> {
        // Dotted module → the tracked file that defines it (first declarer wins, so the
        // later ones are inserted first and overwritten).
        let modules: BTreeMap<String, String> = ctx
            .with_ext(&["py"])
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|file| (python_module_name(file), file.clone()))
            .collect();

        let python = |_: &str| tree_sitter_python::LANGUAGE.into();
        file_refs(
            ctx,
            &["py"],
            python,
            collect_python_modules,
            &|_, module| modules.get(module).cloned(),
        )
    }
}

impl Extractor for RustLang {
    fn extract(&self, ctx: &Ctx<'_>) -> Result<Vec<FileRef>> {
        // Crate identifier (underscored) → the member directory that defines it.
        let mut declared = Vec::new();
        for file in ctx.with_name("Cargo.toml") {
            let Some(src) = ctx.read(file)? else {
                continue;
            };
            if let Ok(CargoToml {
                package: Some(package),
            }) = toml::from_str::<CargoToml>(&src)
            {
                declared.push((package.name.replace('-', "_"), parent_dir(file).to_owned()));
            }
        }
        // first declarer wins, so the later ones are inserted first and overwritten
        let crates: BTreeMap<String, String> = declared.into_iter().rev().collect();

        let rust = |_: &str| tree_sitter_rust::LANGUAGE.into();
        file_refs(ctx, &["rs"], rust, collect_rust_crate_heads, &|_, head| {
            crates.get(head).cloned()
        })
    }
}

impl Extractor for TsJs {
    fn extract(&self, ctx: &Ctx<'_>) -> Result<Vec<FileRef>> {
        const EXTS: [&str; 8] = ["cjs", "cts", "js", "jsx", "mjs", "mts", "ts", "tsx"];
        // the workspace package map from every tracked `package.json` (§9): a package
        // with no `name` is skipped; `main` is kept only when it path-probes to a
        // tracked file
        let mut packages = Vec::new();
        for file in ctx.with_name("package.json") {
            let Some(src) = ctx.read(file)? else {
                continue;
            };
            let Ok(parsed) =
                serde_json::from_str::<PackageJson>(src.trim_start_matches('\u{feff}'))
            else {
                continue;
            };
            let Some(name) = parsed.name else {
                continue;
            };
            let dir = parent_dir(file).to_owned();
            let main = parsed
                .main
                .and_then(|entry| probe_ts(ctx, &join(&dir, &entry)));
            packages.push(Package { dir, main, name });
        }

        file_refs(
            ctx,
            &EXTS,
            ts_language,
            collect_ts_sources,
            &|file, source| resolve_ts(ctx, file, source, &packages),
        )
    }
}

/// Extract `imports` per node (§2.2) across a territory boundary (§4.2).
///
/// Each node id → the sorted, de-duplicated ids of the OTHER nodes it imports, plus the
/// per-edge reference occurrences (§4.2 structural locations). Runs on both `build`
/// and `check`, and only `per_node` reaches the lock, so the lock byte-matches on
/// both paths. A reference whose endpoints share an owner, or whose target resolves
/// outside every node's territory, is dropped.
#[inline]
pub fn extract_imports(
    root: &Path,
    tracked: &[PathBuf],
    territory: &Territory,
) -> Result<Extraction> {
    // a repo-root-relative path as a POSIX string (forward slashes on every platform)
    let files: Vec<String> = tracked
        .iter()
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .collect();
    let ctx = Ctx {
        tracked: files.iter().cloned().collect(),
        files,
        root,
    };
    let extractors: [&dyn Extractor; 4] = [&Elixir, &TsJs, &RustLang, &Python];
    let mut per_node: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut edges: BTreeMap<(String, String), BTreeSet<ImportRef>> = BTreeMap::new();
    for extractor in extractors {
        for reference in extractor.extract(&ctx)? {
            let (Some(from), Some(to)) = (
                territory.owner(&reference.from),
                territory.owner(&reference.to),
            ) else {
                continue;
            };
            if from != to {
                let (from, to) = (from.to_owned(), to.to_owned());
                per_node
                    .entry(from.clone())
                    .or_default()
                    .extend([to.clone()]);
                edges.entry((from, to)).or_default().extend([ImportRef {
                    file: reference.from,
                    line: reference.line,
                    text: reference.text,
                }]);
            }
        }
    }
    Ok(Extraction {
        edges: edges
            .into_iter()
            .map(|(edge, occurrences)| (edge, occurrences.into_iter().collect()))
            .collect(),
        per_node: per_node
            .into_iter()
            .map(|(id, imports)| (id, imports.into_iter().collect()))
            .collect(),
    })
}

// ─── Elixir ───────────────────────────────────────────────────────────────────

/// Collect the full module name of every `defmodule NAME do` in the tree, paired with row 0.
///
/// A `call` led by the identifier `defmodule` whose first argument is an `alias` — in one
/// top-down walk carrying each enclosing module's name down: a `defmodule Inner` nested in
/// `defmodule Outer` declares `Outer.Inner`, as Elixir names it. A `defmodule` named by
/// anything but a plain alias (`__MODULE__.X`) or a `quote` block hides that name, so
/// nothing below either declares a guessed one.
#[expect(
    clippy::single_call_fn,
    reason = "the Elixir extractor's collect callback, handed to file_refs"
)]
fn collect_defmodules(root: Node<'_>, src: &[u8], out: &mut Keys) {
    let mut scope: Vec<(u32, String)> = Vec::new();
    walk(root, |node, depth| {
        scope.retain(|entry| entry.0 < depth);
        if node.kind() != "call" {
            return true;
        }
        let child = |kind| {
            node.children(&mut node.walk())
                .find(|cand| cand.kind() == kind)
        };
        match child("identifier").and_then(|ident| ident.utf8_text(src).ok()) {
            Some("quote") => false,
            Some("defmodule") => {
                let Some(name) = child("arguments")
                    .and_then(|args| args.named_child(0))
                    .filter(|arg| arg.kind() == "alias")
                    .and_then(|alias| alias.utf8_text(src).ok())
                else {
                    return false;
                };
                let name = scope
                    .last()
                    .map_or_else(|| name.to_owned(), |outer| format!("{}.{name}", outer.1));
                out.push((name.clone(), 0));
                scope.push((depth, name));
                true
            }
            _ => true,
        }
    });
}

// ─── TypeScript / JavaScript ──────────────────────────────────────────────────

/// Collect every module specifier paired with its 0-based line: the `string` source
/// of an `import`/`export … from` statement or a TS `import x = require(…)`, and the
/// first string argument of a `require(…)` or dynamic `import(…)` call.
#[expect(
    clippy::single_call_fn,
    reason = "the TS/JS extractor's collect callback, handed to file_refs"
)]
fn collect_ts_sources(root: Node<'_>, src: &[u8], out: &mut Keys) {
    walk(root, |node, _| {
        let row = node.start_position().row;
        match node.kind() {
            "export_statement" | "import_statement" => {
                // the first `string` child's literal value (a direct `from "…"` source)
                let mut cursor = node.walk();
                let string = node
                    .children(&mut cursor)
                    .find(|kid| kid.kind() == "string");
                out.extend(
                    string
                        .and_then(|literal| string_text(literal, src))
                        .map(|source| (source, row)),
                );
            }
            "import_require_clause" => {
                let source = node.child_by_field_name("source");
                out.extend(
                    source
                        .and_then(|literal| string_text(literal, src))
                        .map(|text| (text, row)),
                );
            }
            "call_expression" => {
                if let Some(source) = call_source(node, src) {
                    out.push((source, row));
                }
            }
            _ => {}
        }
        true
    });
}

/// The string-literal specifier of a `require("…")` or dynamic `import("…")` call, or
/// `None` for any other call or a computed specifier.
#[expect(
    clippy::single_call_fn,
    reason = "per call_expression node inside the collect_ts_sources walk, a lazy step"
)]
fn call_source(call: Node<'_>, src: &[u8]) -> Option<String> {
    let function = call.child_by_field_name("function")?;
    if !matches!(
        (function.kind(), function.utf8_text(src).ok()),
        ("import", _) | ("identifier", Some("require"))
    ) {
        return None;
    }
    let args = call.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    let string = args
        .children(&mut cursor)
        .find(|kid| kid.kind() == "string")?;
    string_text(string, src)
}

/// A `string` node's value: its `string_fragment` text, or the empty string when
/// the literal has no fragment (`""`).
fn string_text(string: Node<'_>, src: &[u8]) -> Option<String> {
    let mut cursor = string.walk();
    string
        .children(&mut cursor)
        .find(|kid| kid.kind() == "string_fragment")
        .map_or_else(
            || Some(String::new()),
            |fragment| fragment.utf8_text(src).ok().map(str::to_owned),
        )
}

/// Resolve a TS/JS specifier to a tracked file (§9), or `None` when it is external
/// (a bare specifier naming no workspace package) or unresolvable.
#[expect(
    clippy::single_call_fn,
    reason = "the TS/JS resolve callback, run lazily per reference"
)]
fn resolve_ts(ctx: &Ctx<'_>, from: &str, source: &str, packages: &[Package]) -> Option<String> {
    if source.starts_with('.') {
        return probe_ts(ctx, &join(parent_dir(from), source));
    }
    for package in packages {
        if source == package.name {
            return package
                .main
                .clone()
                .or_else(|| probe_ts(ctx, &join(&package.dir, "index")));
        }
        if let Some(subpath) = source.strip_prefix(&format!("{}/", package.name)) {
            return probe_ts(ctx, &join(&package.dir, subpath));
        }
    }
    None
}

/// Path-probe a module target (an extensionless or exact path) against the tracked
/// set: the exact path, then its TS source under `NodeNext`'s output-extension mapping
/// (`y.js` → `y.ts`/`y.tsx`, `.jsx` → `.tsx`, `.mjs` → `.mts`, `.cjs` → `.cts`), then
/// `target.<ext>`, then `target/index.<ext>` (§9).
fn probe_ts(ctx: &Ctx<'_>, target: &str) -> Option<String> {
    const EXTS: [&str; 8] = ["ts", "tsx", "js", "jsx", "cjs", "mjs", "mts", "cts"];
    const NODE_NEXT: [(&str, &[&str]); 4] = [
        (".cjs", &[".cts"]),
        (".js", &[".ts", ".tsx"]),
        (".jsx", &[".tsx"]),
        (".mjs", &[".mts"]),
    ];
    if ctx.is_tracked(target) {
        return Some(target.to_owned());
    }
    for (js, sources) in NODE_NEXT {
        if let Some(stem) = target.strip_suffix(js)
            && let Some(found) = sources
                .iter()
                .map(|ts| format!("{stem}{ts}"))
                .find(|cand| ctx.is_tracked(cand))
        {
            return Some(found);
        }
    }
    for ext in EXTS {
        let candidate = format!("{target}.{ext}");
        if ctx.is_tracked(&candidate) {
            return Some(candidate);
        }
    }
    for ext in EXTS {
        let candidate = format!("{target}/index.{ext}");
        if ctx.is_tracked(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// The tree-sitter grammar for a TS/JS file: `.tsx` needs the TSX dialect, `.ts`/`.mts`/
/// `.cts` the plain TypeScript one, every other extension the JavaScript grammar.
#[expect(
    clippy::single_call_fn,
    reason = "the TS/JS language callback, handed to file_refs"
)]
fn ts_language(file: &str) -> Language {
    match ext_of(file).as_deref() {
        Some("cts" | "mts" | "ts") => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        Some("tsx") => tree_sitter_typescript::LANGUAGE_TSX.into(),
        _ => tree_sitter_javascript::LANGUAGE.into(),
    }
}

// ─── Rust ─────────────────────────────────────────────────────────────────────

/// Collect the head crate segment of every `use` declaration and `extern crate`
/// paired with its 0-based line, dropping the intra-crate roots
/// `crate`/`self`/`super`.
#[expect(
    clippy::single_call_fn,
    reason = "the Rust extractor's collect callback, handed to file_refs"
)]
fn collect_rust_crate_heads(root: Node<'_>, src: &[u8], out: &mut Keys) {
    walk(root, |node, _| {
        match node.kind() {
            "use_declaration" => {
                let row = node.start_position().row;
                if let Some(clause) = node.child_by_field_name("argument") {
                    use_heads(clause, src, &mut |head| out.push((head, row)));
                }
            }
            "extern_crate_declaration" => {
                if let Some(head) = extern_crate_name(node, src) {
                    out.push((head, node.start_position().row));
                }
            }
            _ => {}
        }
        true
    });
}

/// Emit the head segment of every path a `use` clause names (`foo` in
/// `use foo::bar::Baz`), skipping intra-crate roots. A brace-rooted list
/// (`use {a::x, b::y}`, `use ::{a::x}`) names one head per item.
fn use_heads(clause: Node<'_>, src: &[u8], emit: &mut dyn FnMut(String)) {
    let list = match clause.kind() {
        "use_list" => Some(clause),
        "scoped_use_list" if clause.child_by_field_name("path").is_none() => {
            clause.child_by_field_name("list")
        }
        _ => None,
    };
    if let Some(list) = list {
        let mut cursor = list.walk();
        for item in list.named_children(&mut cursor) {
            use_heads(item, src, emit);
        }
        return;
    }
    let head = clause.utf8_text(src).map_or("", first_path_segment);
    if !matches!(head, "crate" | "self" | "super" | "") {
        emit(head.to_owned());
    }
}

/// The crate name of an `extern crate NAME [as ALIAS]` — the first identifier.
#[expect(
    clippy::single_call_fn,
    reason = "per extern_crate_declaration node inside the Rust walk, a lazy step"
)]
fn extern_crate_name(node: Node<'_>, src: &[u8]) -> Option<String> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .find(|kid| kid.kind() == "identifier")
        .and_then(|ident| ident.utf8_text(src).ok())
        .map(str::to_owned)
}

/// The leading path segment of a Rust use-path text (`crate::model::Node` →
/// `crate`, `a::{b, c}` → `a`), leading `::` stripped.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the unit test below calls it directly"
    )
)]
fn first_path_segment(text: &str) -> &str {
    text.trim_start_matches(':')
        .split(|ch: char| ch == ':' || ch == '{' || ch.is_whitespace())
        .next()
        .unwrap_or("")
        .trim()
}

// ─── Python ───────────────────────────────────────────────────────────────────

/// The dotted module a tracked `.py` file would define: `a/b/c.py` → `a.b.c`,
/// `a/b/__init__.py` → `a.b`.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the unit test below calls it directly"
    )
)]
fn python_module_name(path: &str) -> String {
    let stem = path.strip_suffix(".py").unwrap_or(path);
    let stem = stem.strip_suffix("/__init__").unwrap_or(stem);
    stem.replace('/', ".")
}

/// Collect the dotted module of every `import` and `from`-`import` paired with its
/// 0-based line: each `dotted_name` (or `aliased_import`) under an
/// `import_statement`, and the `module_name` of a `from`-import when it is dotted
/// (relative imports skipped).
#[expect(
    clippy::single_call_fn,
    reason = "the Python extractor's collect callback, handed to file_refs"
)]
fn collect_python_modules(root: Node<'_>, src: &[u8], out: &mut Keys) {
    walk(root, |node, _| {
        match node.kind() {
            "import_statement" => {
                let mut cursor = node.walk();
                for child in node.children(&mut cursor) {
                    match child.kind() {
                        "dotted_name" => {
                            if let Ok(text) = child.utf8_text(src) {
                                out.push((text.to_owned(), child.start_position().row));
                            }
                        }
                        "aliased_import" => {
                            if let Some(name) = child.child_by_field_name("name")
                                && let Ok(text) = name.utf8_text(src)
                            {
                                out.push((text.to_owned(), child.start_position().row));
                            }
                        }
                        _ => {}
                    }
                }
            }
            "import_from_statement" => {
                if let Some(module) = node.child_by_field_name("module_name")
                    && module.kind() == "dotted_name"
                    && let Ok(text) = module.utf8_text(src)
                {
                    out.push((text.to_owned(), module.start_position().row));
                }
            }
            _ => {}
        }
        true
    });
}

// ─── shared helpers ───────────────────────────────────────────────────────────

/// The references the tracked `exts` files draw, in sorted file order.
///
/// Each file is read, parsed, walked by `collect` into `(key, 0-based row)` pairs and
/// resolved to its defining file on one of up to one thread per core — parsing dominates
/// extraction, and a tree never outlives its file. A file [`Ctx::read`] skips draws none;
/// the first failure in file order wins, as a serial loop would report it. A grammar-load
/// or parse failure is a §5.3 internal error (exit 3) — the extractor crashing, never a
/// repo-out-of-spec case.
fn file_refs(
    ctx: &Ctx<'_>,
    exts: &'static [&'static str],
    language: fn(&str) -> Language,
    collect: fn(Node<'_>, &[u8], &mut Keys),
    resolve: &(dyn Fn(&str, &str) -> Option<String> + Sync),
) -> Result<Vec<FileRef>> {
    let files: Vec<_> = ctx.with_ext(exts).collect();
    let per_file = par_map(&files, |file| {
        let Some(src) = ctx.read(file)? else {
            return Ok(Vec::new());
        };
        let mut parser = Parser::new();
        parser
            .set_language(&language(file))
            .map_err(|err| SteleError::internal(format!("load grammar for {file}: {err}")))?;
        let tree = parser
            .parse(&src, None)
            .ok_or_else(|| SteleError::internal(format!("tree-sitter failed to parse {file}")))?;
        let mut keys = Vec::new();
        collect(tree.root_node(), src.as_bytes(), &mut keys);
        Ok(keys
            .into_iter()
            .filter_map(|(key, row)| {
                Some(FileRef {
                    from: (*file).clone(),
                    line: row.saturating_add(1),
                    // the reference's own trimmed line, used verbatim in structural
                    // locations (§4.2)
                    text: src.lines().nth(row).unwrap_or("").trim().to_owned(),
                    to: resolve(file, &key)?,
                })
            })
            .collect())
    });
    Ok(per_file
        .into_iter()
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect())
}

/// Collect every Elixir module reference paired with its 0-based line.
///
/// One entry per occurrence, so the structural class can locate each reference. A dotted
/// module name is a single `alias` node in this grammar, but a multi-alias brace group
/// (`alias A.B.{C, D}`, and the analogous `import`/`require`/`use` forms) parses as a
/// `dot` whose `left` is the shared prefix `alias` and whose `right` is a `tuple` of
/// leaf `alias`es. Such a group is EXPANDED into its component modules (`A.B.C`,
/// `A.B.D`); the bare prefix `A.B` is NOT itself a reference, so the group's inner
/// aliases are consumed here and never collected standalone.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the Elixir extractor's collect callback, handed to file_refs; a unit test calls it directly"
    )
)]
fn collect_module_refs(root: Node<'_>, src: &[u8], out: &mut Keys) {
    walk(root, |node, _| {
        if node.kind() == "dot"
            && let Some(tuple) = node
                .child_by_field_name("right")
                .filter(|right| right.kind() == "tuple")
            && let Some(prefix) = node
                .child_by_field_name("left")
                .and_then(|left| left.utf8_text(src).ok())
        {
            let mut cursor = tuple.walk();
            for member in tuple
                .children(&mut cursor)
                .filter(|kid| kid.kind() == "alias")
            {
                if let Ok(name) = member.utf8_text(src) {
                    out.push((format!("{prefix}.{name}"), member.start_position().row));
                }
            }
            return false;
        }
        if node.kind() == "alias"
            && let Ok(text) = node.utf8_text(src)
        {
            out.push((text.to_owned(), node.start_position().row));
            return false;
        }
        true
    });
}

/// A POSIX path's lowercased final extension without the dot, or `None`.
fn ext_of(path: &str) -> Option<String> {
    let (stem, ext) = basename(path).rsplit_once('.')?;
    (!stem.is_empty()).then(|| ext.to_ascii_lowercase())
}

/// A POSIX path's final segment.
fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// A POSIX path's parent directory (`""` for a root-level path).
fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// Lexically join a relative path onto a base directory, collapsing `.`/`..`
/// segments (no filesystem access): `join("packages/shared/test", "../src/money")`
/// → `packages/shared/src/money`.
fn join(base: &str, rel: &str) -> String {
    let mut stack: Vec<&str> = if base.is_empty() {
        Vec::new()
    } else {
        base.split('/').collect()
    };
    for segment in rel.split('/') {
        match segment {
            "" | "." => {}
            ".." => stack.truncate(stack.len().saturating_sub(1)),
            other => stack.push(other),
        }
    }
    stack.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The module references [`collect_module_refs`] finds in one Elixir source, in
    /// occurrence order (lines dropped) — the harness for the brace-expansion tests.
    fn module_refs(src: &str) -> Vec<String> {
        let mut parser = Parser::new();
        let language: Language = tree_sitter_elixir::LANGUAGE.into();
        parser.set_language(&language).unwrap();
        let tree = parser.parse(src, None).unwrap();
        let mut out = Vec::new();
        collect_module_refs(tree.root_node(), src.as_bytes(), &mut out);
        out.into_iter().map(|(name, _)| name).collect()
    }

    #[test]
    fn elixir_brace_group_expands_to_component_modules() {
        // Every directive form parses to the same dot+tuple shape, so all four expand.
        for directive in ["alias", "import", "require", "use"] {
            let refs = module_refs(&format!("{directive} A.B.{{C, D}}\n"));
            assert!(refs.contains(&"A.B.C".to_owned()), "{directive}: {refs:?}");
            assert!(refs.contains(&"A.B.D".to_owned()), "{directive}: {refs:?}");
            // The bare prefix and the tuple members are NOT references on their own —
            // collecting `A.B`/`C`/`D` standalone is exactly the F3 false-finding bug.
            assert!(!refs.contains(&"A.B".to_owned()), "{directive}: {refs:?}");
            assert!(!refs.contains(&"C".to_owned()), "{directive}: {refs:?}");
        }
    }

    #[test]
    fn elixir_single_alias_group_expands() {
        assert_eq!(module_refs("alias A.{B}\n"), vec!["A.B".to_owned()]);
    }

    #[test]
    fn elixir_plain_and_qualified_refs_are_unchanged() {
        // A plain dotted alias is one node; a qualified call receiver is the left alias.
        assert_eq!(module_refs("alias A.B.C\n"), vec!["A.B.C".to_owned()]);
        assert_eq!(module_refs("A.B.C.call()\n"), vec!["A.B.C".to_owned()]);
    }

    #[test]
    fn join_collapses_dot_and_parent_segments() {
        assert_eq!(
            join("packages/shared/test", "../src/money"),
            "packages/shared/src/money"
        );
        assert_eq!(join("a/b", "./c"), "a/b/c");
        assert_eq!(join("", "pkg/index"), "pkg/index");
    }

    #[test]
    fn ext_and_basename_ignore_dotfiles_and_dirs() {
        assert_eq!(ext_of("a/b/money.test.ts").as_deref(), Some("ts"));
        assert_eq!(ext_of("a/b/Makefile"), None);
        assert_eq!(ext_of("a/.gitignore"), None);
        assert_eq!(basename("a/b/c.rs"), "c.rs");
        assert_eq!(parent_dir("a/b/c.rs"), "a/b");
        assert_eq!(parent_dir("top.rs"), "");
    }

    #[test]
    fn python_module_name_maps_files_and_packages() {
        assert_eq!(python_module_name("a/b/c.py"), "a.b.c");
        assert_eq!(python_module_name("a/b/__init__.py"), "a.b");
        assert_eq!(python_module_name("top.py"), "top");
    }

    #[test]
    fn first_path_segment_takes_the_crate_head() {
        assert_eq!(first_path_segment("crate::model::Node"), "crate");
        assert_eq!(first_path_segment("foo::bar::Baz"), "foo");
        assert_eq!(first_path_segment("a::{b, c}"), "a");
        assert_eq!(first_path_segment("::external::thing"), "external");
    }
}
