//! Import-extraction integration tests (SPEC §2.3 `imports`, §4.2 territory
//! attribution). Each test materializes a tiny two-node tree — two AGENTS.md
//! blocks over real source files — in a git repo, runs `stele build`, and reads
//! the resulting `extracted.imports` out of the lock. The invariants under test,
//! per language: a cross-node import is recorded, a same-node reference is
//! dropped, an external package is ignored, duplicates collapse, and the arrays
//! are deterministic across builds.

mod common;

#[cfg(test)]
mod tests {
    use crate::common::Fixture;
    use std::collections::BTreeMap;
    use stele::lock::{self, Lock};

    const LOCK_PATH: &str = ".stele/graph.lock";

    /// The system node's stele block: a bare root so every file has a territory owner.
    const ROOT_BLOCK: &str = "# root\n\n```stele\nkind: system\npurpose: root\n```\n";

    /// Build `fixture` and return `node id → extracted.imports` for every node.
    fn imports_of(fixture: &Fixture) -> BTreeMap<String, Vec<String>> {
        let build = fixture.run(&["build"]);
        assert_eq!(build.code, 0, "build failed: {}", build.combined());
        let lock: Lock = lock::parse_lock(&fixture.read(LOCK_PATH)).expect("lock parses");
        lock.nodes
            .into_iter()
            .map(|(id, node)| (id, node.extracted.imports))
            .collect()
    }

    /// A container-node stele block declaring the given id's directory as its own.
    fn node_block(name: &str) -> String {
        format!("# {name}\n\n```stele\nkind: component\npurpose: {name}\n```\n")
    }

    // ─── Elixir ───────────────────────────────────────────────────────────────────

    // Elixir: an `alias` to a module a sibling node defines is a cross-node import; a
    // reference to a module the same node owns is dropped; an external module (no
    // `defmodule` anywhere) is ignored; a duplicate reference collapses to one entry. A nested
    // `defmodule` declares its full dotted name, so shared's `AcmeWeb.Refund` binds web.
    #[test]
    fn elixir_records_cross_node_drops_same_node_ignores_external() {
        let fixture = Fixture::bare();
        fixture.write("AGENTS.md", ROOT_BLOCK);
        fixture.write("apps/web/AGENTS.md", &node_block("web"));
        fixture.write("packages/shared/AGENTS.md", &node_block("shared"));

        // shared defines AcmeShared.Money and calls web's nested AcmeWeb.Refund.
        fixture.write(
        "packages/shared/lib/money.ex",
        "defmodule AcmeShared.Money do\n  def new(c), do: c\n  def r, do: AcmeWeb.Refund.g()\nend\n",
    );
        // web defines two modules; one aliases the other (same node → dropped), both
        // alias shared's Money (cross-node, twice → deduped), plus an external.
        fixture.write(
        "apps/web/lib/charge.ex",
        "defmodule AcmeWeb.Charge do\n  alias AcmeShared.Money\n  alias AcmeWeb.Refund\n  require Logger\n  def f, do: Money.new(1)\nend\n",
    );
        fixture.write(
        "apps/web/lib/refund.ex",
        "defmodule AcmeWeb do\n  defmodule Refund do\n    alias AcmeShared.Money\n    def g, do: Money.new(2)\n  end\nend\n",
    );
        // A tracked source gone from the working tree is skipped, never read.
        fixture.write("apps/web/lib/gone.ex", "");
        fixture.commit("elixir fixture");
        fixture.delete_file("apps/web/lib/gone.ex");

        let imports = imports_of(&fixture);
        assert_eq!(imports["apps/web"], vec!["packages/shared"]);
        assert_eq!(imports["packages/shared"], vec!["apps/web"]);
    }

    // Elixir: a `defmodule` under one named `__MODULE__.X`, or under a `quote`, declares no
    // guessed name, so it never shadows the real `Outer.Deep`/`Base2.Helper` (first declarer
    // wins, and `a` sorts first): use binds real, real binds nothing. A 400-deep nest still
    // declares its full dotted name, in one top-down walk.
    #[test]
    fn elixir_unnameable_nesting_declares_nothing_and_deep_nesting_names_fully() {
        let fixture = Fixture::bare();
        fixture.write("AGENTS.md", ROOT_BLOCK);
        for node in ["a", "real", "use"] {
            fixture.write(&format!("{node}/AGENTS.md"), &node_block(node));
        }
        fixture.write(
        "a/lib/outer.ex",
        "defmodule Outer do\n  defmodule __MODULE__.Dyn do\n    defmodule Deep do\n    end\n  end\nend\n",
    );
        fixture.write(
        "a/lib/base2.ex",
        "defmodule Base2 do\n  defmacro __using__(_) do\n    quote do\n      defmodule Helper do\n      end\n    end\n  end\nend\n",
    );
        let deep: Vec<String> = (0..400).map(|depth| format!("M{depth}")).collect();
        fixture.write(
            "a/lib/deep.ex",
            &format!(
                "{}{}",
                deep.iter()
                    .map(|module| ["defmodule ", module, " do\n"].concat())
                    .collect::<String>(),
                "end\n".repeat(400)
            ),
        );
        fixture.write("real/lib/deep.ex", "defmodule Outer.Deep do\nend\n");
        fixture.write("real/lib/helper.ex", "defmodule Base2.Helper do\nend\n");
        fixture.write(
        "use/lib/use.ex",
        &format!(
            "defmodule Use do\n  def f, do: {{Outer.Deep.f(), Base2.Helper.f(), {}.f()}}\nend\n",
            deep.join(".")
        ),
    );
        fixture.commit("elixir nesting fixture");

        let imports = imports_of(&fixture);
        assert!(imports["real"].is_empty(), "real: {:?}", imports["real"]);
        assert_eq!(imports["use"], vec!["a", "real"]);
    }

    // ─── TypeScript / JavaScript ──────────────────────────────────────────────────

    // TS/JS: a relative import, `require` or string-literal dynamic `import()` crossing a node
    // boundary resolves by extension- or index-probing and is recorded (a computed `import()`
    // is ignored); a bare specifier naming no workspace package is external and ignored; a
    // workspace package-name (or subpath) import resolves through `package.json`, an
    // unreadable one naming nothing.
    #[test]
    fn ts_records_relative_cross_node_and_workspace_package() {
        let fixture = Fixture::bare();
        fixture.write("AGENTS.md", ROOT_BLOCK);
        fixture.write("web/AGENTS.md", &node_block("web"));
        fixture.write("shared/AGENTS.md", &node_block("shared"));

        fixture.write(
            "shared/package.json",
            "{ \"name\": \"@acme/shared\", \"main\": \"src/money.ts\" }\n",
        );
        fixture.write(
            "shared/src/money.ts",
            "export function money(c: number) {\n  return c;\n}\n",
        );
        // web imports shared every way (relative, workspace name, subpath, require → deduped
        // to one edge) plus an external package and same-node imports (dropped).
        fixture.write(
        "web/index.ts",
        "import { money } from \"../shared/src/money\";\nimport { money as m } from \"@acme/shared\";\nimport { money as s } from \"@acme/shared/src/money\";\nimport express from \"express\";\nimport { local } from \"./helper\";\nimport { lib } from \"./lib\";\nimport { gone } from \"./gone\";\nexport { money, m, s, express, local, lib, gone };\n",
    );
        fixture.write("web/helper.tsx", "export const local = 1;\n");
        fixture.write(
        "shared/src/lazy.ts",
        "export const lazy = () => import(\"../../web/helper\");\nexport const any = (p: string) => import(p);\n",
    );
        fixture.write("web/lib/index.ts", "export const lib = 1;\n");
        fixture.write(
            "web/legacy.js",
            "require(\"../shared/src/money\");\nrequire(\"\");\n",
        );
        fixture.write("web/package.json", "not json\n");
        fixture.write("gone/package.json", "");
        fixture.commit("ts fixture");
        fixture.delete_file("gone/package.json");

        let imports = imports_of(&fixture);
        assert_eq!(imports["web"], vec!["shared"]);
        assert_eq!(imports["shared"], vec!["web"]);
    }

    // TS: `.mts`/`.cts` sources are scanned with the TypeScript grammar and probed as targets,
    // `import x = require(…)` is a reference, and a NodeNext specifier naming the emitted
    // `.js`/`.jsx`/`.mjs`/`.cjs` resolves to its tracked `.ts`/`.tsx`/`.mts`/`.cts` source.
    #[test]
    fn ts_resolves_node_next_specifiers_and_import_require() {
        let fixture = Fixture::bare();
        fixture.write("AGENTS.md", ROOT_BLOCK);
        for node in ["a", "b", "c", "d", "e", "f"] {
            fixture.write(&format!("{node}/AGENTS.md"), &node_block(node));
        }
        fixture.write(
        "a/main.cts",
        "import b = require(\"../b/lib\");\nimport { c } from \"../c/y.js\";\nexport { b, c };\n",
    );
        fixture.write(
        "a/esm.mts",
        "import { d } from \"../d/v.jsx\";\nimport { e } from \"../e/z.mjs\";\nimport { f } from \"../f/w.cjs\";\nexport { d, e, f };\n",
    );
        fixture.write("b/lib.mts", "export const b = 1;\n");
        fixture.write("c/y.ts", "export const c = 1;\n");
        fixture.write("d/v.tsx", "export const d = 1;\n");
        fixture.write("e/z.mts", "export const e = 1;\n");
        fixture.write("f/w.cts", "export const f = 1;\n");
        fixture.commit("node next fixture");

        let imports = imports_of(&fixture);
        assert_eq!(imports["a"], vec!["b", "c", "d", "e", "f"]);
    }

    // ─── Rust ─────────────────────────────────────────────────────────────────────

    // Rust: a `use` or `extern crate` whose head is another workspace member's crate name
    // is a cross-node import (hyphens folded to underscores); `crate::`/`std::` never
    // cross; duplicate `use`s of the same crate collapse; a virtual-workspace or unreadable
    // `Cargo.toml` names no crate.
    #[test]
    fn rust_records_workspace_member_use_ignores_std_and_intra_crate() {
        let fixture = Fixture::bare();
        fixture.write("AGENTS.md", ROOT_BLOCK);
        fixture.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
        fixture.write("crates/gone/Cargo.toml", "");
        fixture.write("crates/web/AGENTS.md", &node_block("web"));
        fixture.write("crates/shared/AGENTS.md", &node_block("shared"));

        fixture.write(
            "crates/shared/Cargo.toml",
            "[package]\nname = \"acme-shared\"\nversion = \"0.1.0\"\n",
        );
        fixture.write("crates/shared/src/lib.rs", "pub fn money() {}\n");
        fixture.write(
            "crates/web/Cargo.toml",
            "[package]\nname = \"acme-web\"\nversion = \"0.1.0\"\n",
        );
        // web uses acme_shared twice (deduped), plus std and its own crate (dropped).
        fixture.write(
        "crates/web/src/lib.rs",
        "extern crate acme_shared;\nuse acme_shared::money;\nuse acme_shared::money as m;\nuse std::collections::BTreeMap;\nuse crate::helper;\nmod helper {}\n",
    );
        fixture.commit("rust fixture");
        fixture.delete_file("crates/gone/Cargo.toml");

        let imports = imports_of(&fixture);
        assert_eq!(imports["crates/web"], vec!["crates/shared"]);
        assert_eq!(imports["crates/shared"], Vec::<String>::new());
    }

    // Rust: a brace-rooted `use {…}` list (bare, `::`-rooted or nested) names one head per
    // item, aliases and globs included; intra-crate items inside it stay dropped.
    #[test]
    fn rust_brace_rooted_use_list_names_each_head() {
        let fixture = Fixture::bare();
        fixture.write("AGENTS.md", ROOT_BLOCK);
        for name in ["a", "b", "c", "d", "e"] {
            fixture.write(&format!("{name}/AGENTS.md"), &node_block(name));
            fixture.write(
                &format!("{name}/Cargo.toml"),
                &format!("[package]\nname = \"{name}-core\"\nversion = \"0.1.0\"\n"),
            );
            fixture.write(&format!("{name}/src/lib.rs"), "pub fn f() {}\n");
        }
        fixture.write(
        "a/src/main.rs",
        "use {b_core::f, crate::g, self::h};\nuse ::{c_core::f as cf};\nuse {{d_core::*}, e_core::{f as ef}};\nfn g() {}\nmod h {}\n",
    );
        fixture.commit("brace use fixture");

        let imports = imports_of(&fixture);
        assert_eq!(imports["a"], vec!["b", "c", "d", "e"]);
    }

    // ─── Python ───────────────────────────────────────────────────────────────────

    // Python: an `import`/`from`-`import` naming a dotted module another node defines
    // is a cross-node import; a same-node module reference is dropped; a stdlib/pip
    // module that maps to no tracked file is ignored; duplicates collapse. With no system
    // node, a file outside every territory imports nothing.
    #[test]
    fn python_records_dotted_module_drops_same_node_ignores_stdlib() {
        let fixture = Fixture::bare();
        fixture.write("web/AGENTS.md", &node_block("web"));
        fixture.write("shared/AGENTS.md", &node_block("shared"));

        fixture.write("shared/money.py", "def money(c):\n    return c\n");
        // web imports shared.money three ways (deduped), a stdlib module (ignored), and a
        // sibling web module (same node → dropped).
        fixture.write(
        "web/app.py",
        "import shared.money\nimport shared.money as sm\nfrom shared.money import money\nimport os\nimport web.helper\n",
    );
        fixture.write("web/helper.py", "helper = 1\n");
        fixture.write("web/gone.py", "");
        // Outside every territory: misattributed to shared, top.py would make shared import web.
        fixture.write("top.py", "import web.helper\n");
        fixture.commit("python fixture");
        fixture.delete_file("web/gone.py");

        let imports = imports_of(&fixture);
        assert_eq!(imports["web"], vec!["shared"]);
        assert_eq!(imports["shared"], Vec::<String>::new());
    }

    // ─── determinism ──────────────────────────────────────────────────────────────

    // Two consecutive builds of a multi-language tree produce byte-identical locks:
    // extraction order is a pure function of the sorted tracked set (§3.2).
    #[test]
    fn extraction_is_deterministic_across_runs() {
        let fixture = Fixture::acme();
        assert_eq!(fixture.run(&["build"]).code, 0);
        let first = fixture.read(LOCK_PATH);
        assert_eq!(fixture.run(&["build"]).code, 0);
        let second = fixture.read(LOCK_PATH);
        assert_eq!(first, second, "second build diverged from the first");
    }

    // The acme fixture's billing node imports exactly store + shared (EXAMPLE §6), and
    // a container's test file importing a child component is attributed to the
    // container (§4.2 territory, non-inheriting).
    #[test]
    fn acme_billing_imports_match_the_worked_example() {
        let fixture = Fixture::acme();
        let imports = imports_of(&fixture);
        assert_eq!(
            imports["apps/web/lib/billing"],
            vec!["apps/web/lib/store", "packages/shared"],
        );
        // The store node imports shared (subscription.ex aliases AcmeShared.Money).
        assert_eq!(imports["apps/web/lib/store"], vec!["packages/shared"]);
        // Leaf providers and the worker import nothing across a boundary.
        assert_eq!(imports["packages/shared"], Vec::<String>::new());
        assert_eq!(imports["apps/worker"], Vec::<String>::new());
    }
}
