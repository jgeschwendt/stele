//! The read/query CLI surface (SPEC §5.1, §5.3) over a committed lock: `root`, `node`,
//! `unfold`, `invariants`, `hazards`, `nodes`, and `check --report`, plus the shared
//! lock-presence gate and the `--json` envelope. Each probe copies the acme fixture
//! (`tests/common`), builds the lock, then exercises one verb — the successCriteria
//! probes 1–7 and 10 as integration tests. Probes 8–9 (the full adoption walkthrough)
//! live in `tests/walkthrough.rs`.

mod common;

#[cfg(test)]
mod tests {
    use crate::common;
    use crate::common::Fixture;
    use std::env::temp_dir;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::symlink;
    use std::process::Command;
    use std::sync::mpsc::channel;
    use std::thread::spawn;
    use std::time::Duration;

    /// Build the committed lock, asserting success — the precondition every read verb needs
    /// (§5.3: a missing lock is exit 2 "run stele build").
    fn built() -> Fixture {
        let fixture = Fixture::acme();
        let build = fixture.run(&["build"]);
        assert_eq!(build.code, 0, "{}", build.combined());
        fixture
    }

    // Probe 1 — `stele root` renders the §6 initialContext: identity, command table,
    // hazard banner, router, index pointers, and the two engine lines, in order.
    #[test]
    fn root_renders_the_six_item_initial_context() {
        let fixture = built();
        let root = fixture.run(&["root"]);
        assert_eq!(root.code, 0, "{}", root.combined());
        let out = root.stdout;

        // Item 1: identity line (the system node's purpose).
        assert!(
            out.starts_with("Subscription billing platform"),
            "identity line first:\n{out}"
        );
        // Item 2: the command table (from the system node's commands).
        assert!(out.contains("## Commands"), "{out}");
        assert!(out.contains("mise install && mix deps.get"), "{out}");
        // Items 3–6 reuse the emit renderers.
        assert!(out.contains("## Hazards (2 active)"), "{out}");
        assert!(out.contains("→ ※ dunning-batch"), "{out}");
        assert!(out.contains("## Map"), "{out}");
        assert!(out.contains("`stele unfold apps/web`"), "{out}");
        assert!(
            out.contains("All invariants: `.stele/index/invariants.md`"),
            "{out}"
        );
        assert!(out.contains("MCP: `stele serve`."), "{out}");
        assert!(
            out.contains("No engine → everything above is complete"),
            "{out}"
        );
    }

    // Probe 2 — `stele node <abbrev>` resolves an unambiguous final-segment abbreviation
    // and prints every field of the resolved node.
    #[test]
    fn node_resolves_abbreviation_and_prints_all_fields() {
        let fixture = built();
        let node = fixture.run(&["node", "billing"]);
        assert_eq!(node.code, 0, "{}", node.combined());
        let out = node.stdout;

        assert!(out.starts_with("apps/web/lib/billing (component)"), "{out}");
        assert!(out.contains("purpose: Charges, refunds"), "{out}");
        assert!(
            out.contains("test: MIX_ENV=test mix test apps/web/test/billing"),
            "{out}"
        );
        assert!(
            out.contains("depends: apps/web/lib/store, packages/shared"),
            "{out}"
        );
        assert!(out.contains("decided_by: § 0007"), "{out}");
        // Claims carry their slug, prose, anchor, and resolved location.
        assert!(
            out.contains("[refund-cap]")
                && out.contains("※ refund-cap → apps/web/lib/billing/refund.ex:18"),
            "{out}"
        );
        assert!(out.contains("[webhook-verify]"), "{out}");
        assert!(out.contains("budget: 600"), "{out}");
    }

    // Probe 3 — an unknown node id is an input error (exit 2) that lists candidates: the ids
    // containing the query when there are any, else every id; an abbreviation two nodes share is
    // ambiguous, naming both.
    #[test]
    fn node_unknown_id_exits_two_with_candidates() {
        let fixture = Fixture::acme();
        fixture.write(
            "packages/shared/store/AGENTS.md",
            "```stele\nkind: component\n```\n",
        );
        fixture.commit("a second node whose final segment is `store`");
        assert_eq!(fixture.run(&["build"]).code, 0);
        for (query, says, absent) in [
            (
                "does-not-exist",
                "no node \"does-not-exist\"; candidates: /, apps/web,",
                "",
            ),
            (
                "web/lib",
                "no node \"web/lib\"; candidates: apps/web/lib/billing, apps/web/lib/store\n",
                "/,",
            ),
            (
                "store",
                "node \"store\" is ambiguous — it abbreviates apps/web/lib/store, packages/shared/store",
                "candidates",
            ),
        ] {
            let node = fixture.run(&["node", query]);
            let out = node.combined();
            assert_eq!(node.code, 2, "{query}: {out}");
            assert!(out.contains(says), "{out}");
            assert!(absent.is_empty() || !out.contains(absent), "{out}");
        }
    }

    // Probe 4 — `stele unfold <id> --depth 2` prints the node plus neighbours out to two
    // hops (depth 1: children + depends; depth 2: their neighbours).
    #[test]
    fn unfold_expands_two_hops() {
        let fixture = built();
        let unfold = fixture.run(&["unfold", "apps/web", "--depth", "2"]);
        assert_eq!(unfold.code, 0, "{}", unfold.combined());
        let out = unfold.stdout;
        // Flag order is free: `--depth 2` before the id reads the same.
        assert_eq!(
            fixture.run(&["unfold", "--depth", "2", "apps/web"]).stdout,
            out
        );

        assert!(out.starts_with("apps/web (container)"), "{out}");
        assert!(out.contains("neighbours (depth 2):"), "{out}");
        // Hop 1: the two child components.
        assert!(out.contains("apps/web/lib/billing · component"), "{out}");
        assert!(out.contains("apps/web/lib/store · component"), "{out}");
        // Hop 2: reached only through a hop-1 node's depends (billing/store → shared).
        assert!(out.contains("packages/shared · container"), "{out}");

        // Depth 1 (default) does NOT reach the second hop.
        let shallow = fixture.run(&["unfold", "apps/web"]);
        assert_eq!(shallow.code, 0, "{}", shallow.combined());
        assert!(
            !shallow.stdout.contains("packages/shared"),
            "depth 1 must not reach hop 2:\n{}",
            shallow.stdout
        );
        // A node with no children and no depends has no neighbours.
        let leaf = fixture.run(&["unfold", "packages/shared"]).stdout;
        assert!(
            leaf.ends_with("neighbours (depth 1):\n  (none)\n\n"),
            "{leaf}"
        );

        // A flag where the id belongs is the usage error, not a node named `--depth`.
        let missing = fixture.run(&["unfold", "--depth", "2"]);
        assert_eq!(missing.code, 2, "{}", missing.combined());
        assert!(
            missing.stderr.contains("usage: stele unfold"),
            "{}",
            missing.stderr
        );

        // The walk stops when the graph runs out, not when the depth does: u32::MAX hops
        // over an exhausted frontier ran ~100 s and blocked a single-threaded `serve`.
        let (sender, receiver) = channel();
        drop(spawn(move || {
            sender.send(fixture.run(&["unfold", "apps/web", "--depth", "4294967295"]))
        }));
        let deep = receiver
            .recv_timeout(Duration::from_secs(20))
            .expect("unfold --depth 4294967295 must stop when the graph is exhausted");
        assert_eq!(deep.code, 0, "{}", deep.combined());
        assert!(deep.stdout.contains("packages/shared"), "{}", deep.stdout);
    }

    // Probe 5 — `stele invariants --touching <path>` surfaces the owning node's invariants
    // PLUS its ancestors' (upward exposure): billing pulls the SYSTEM money invariant.
    #[test]
    fn invariants_touching_surfaces_ancestor_exposure() {
        let fixture = built();
        let inv = fixture.run(&["invariants", "--touching", "apps/web/lib/billing"]);
        assert_eq!(inv.code, 0, "{}", inv.combined());
        let out = inv.stdout;

        // billing's own two invariants…
        assert!(
            out.contains("apps/web/lib/billing · billing-idempotency"),
            "{out}"
        );
        assert!(out.contains("apps/web/lib/billing · refund-cap"), "{out}");
        // …and the system-node money invariant, surfaced upward (EXAMPLE §7 step 3).
        assert!(out.contains("/ · money-type"), "{out}");

        // A sibling that does NOT descend from billing sees only the system invariant.
        let store = fixture.run(&["invariants", "--touching", "apps/web/lib/store"]);
        assert_eq!(store.code, 0, "{}", store.combined());
        assert!(store.stdout.contains("/ · money-type"), "{}", store.stdout);
        assert!(
            !store.stdout.contains("refund-cap"),
            "store must not see billing's invariant:\n{}",
            store.stdout
        );
    }

    // §2.1 `id:` override: the lock keeps the declaring file, so emit writes that file (and its
    // shim and router row) and `--touching` attributes by directory, never by id.
    #[test]
    fn id_override_routes_by_the_declaring_file() {
        let fixture = Fixture::acme();
        fixture.write(
        "docs/AGENTS.md",
        "```stele\nkind: component\nid: documentation\npurpose: docs\ninvariants:\n  - claim: docs stay current\n    anchor: ※ docs-current\n```\n\n<!-- @stele -->\n<!-- @end -->\n",
    );
        fixture.write("docs/guide.md", "<!-- ※ docs-current -->\n");
        fixture.commit("declare an id-override node");
        for verb in [&["build"][..], &["emit"], &["emit", "--check"]] {
            let run = fixture.run(verb);
            assert_eq!(run.code, 0, "{verb:?}: {}", run.combined());
        }
        assert!(
            fixture
                .read("docs/AGENTS.md")
                .contains("※ docs-current → guide.md:1")
        );
        assert_eq!(fixture.read("docs/CLAUDE.md"), "@AGENTS.md\n");
        assert!(
            fixture
                .read("AGENTS.md")
                .contains("or read `docs/AGENTS.md`")
        );
        let inv = fixture.run(&["invariants", "--touching", "docs/x.md"]);
        assert!(
            inv.stdout.contains("documentation · docs-current"),
            "{}",
            inv.combined()
        );
    }

    // Probe 6 — `stele hazards --node <id>` reports just that node's hazards (no upward
    // exposure, the §4.2 contrast to invariants).
    #[test]
    fn hazards_filtered_by_node() {
        let fixture = built();
        let hz = fixture.run(&["hazards", "--node", "apps/worker"]);
        assert_eq!(hz.code, 0, "{}", hz.combined());
        assert!(
            hz.stdout.contains("apps/worker · dunning-batch"),
            "{}",
            hz.stdout
        );
        // The billing webhook hazard belongs to another node and must not appear.
        assert!(
            !hz.stdout.contains("webhook-verify"),
            "node filter leaked another node's hazard:\n{}",
            hz.stdout
        );

        // Unfiltered, every active hazard shows.
        let all = fixture.run(&["hazards"]);
        assert_eq!(all.code, 0, "{}", all.combined());
        assert!(all.stdout.contains("dunning-batch"), "{}", all.stdout);
        assert!(all.stdout.contains("webhook-verify"), "{}", all.stdout);
    }

    // Probe 7 — `stele nodes --kind <kind>` lists nodes filtered by kind.
    #[test]
    fn nodes_filtered_by_kind() {
        let fixture = built();
        let containers = fixture.run(&["nodes", "--kind", "container"]);
        assert_eq!(containers.code, 0, "{}", containers.combined());
        let out = containers.stdout;
        assert!(out.contains("apps/web · container"), "{out}");
        assert!(out.contains("apps/worker · container"), "{out}");
        assert!(out.contains("packages/shared · container"), "{out}");
        // A component must be filtered out.
        assert!(
            !out.contains("apps/web/lib/billing"),
            "kind filter leaked a component:\n{out}"
        );
        // The auxiliary kinds (§2.1) are kinds too: a valid query, never a bad flag.
        for kind in ["adr", "anchor"] {
            let aux = fixture.run(&["nodes", "--kind", kind]);
            assert_eq!(aux.code, 0, "{}", aux.combined());
        }
    }

    // Probe 10 — the shared lock-presence gate (§5.3) and the `check --report` governance
    // section (§4.2), including the `--json` envelope shape.
    #[test]
    fn lock_gate_and_report_and_json_envelope() {
        // (a) A read verb with no committed lock is exit 2 "run stele build".
        let fresh = Fixture::acme();
        let ungated = fresh.run(&["root"]);
        assert_eq!(ungated.code, 2, "{}", ungated.combined());
        assert!(
            ungated.combined().contains("run stele build"),
            "{}",
            ungated.combined()
        );

        // …and the gate rides the JSON envelope too (ok:false, exit:2).
        let ungated_json = fresh.run(&["root", "--json"]);
        assert_eq!(ungated_json.code, 2, "{}", ungated_json.combined());
        assert!(
            ungated_json.stdout.contains("\"ok\":false")
                && ungated_json.stdout.contains("\"exit\":2"),
            "{}",
            ungated_json.stdout
        );

        // (b) After build, `check --report` exits 0 and prints the allow-entries section
        // (empty on acme — the header still shows the governance surface).
        let fixture = built();
        let report = fixture.run(&["check", "--report"]);
        assert_eq!(report.code, 0, "{}", report.combined());
        assert!(
            report.combined().contains("allow entries (0):"),
            "{}",
            report.combined()
        );

        // (c) A successful verb's `--json` envelope carries the verb name and ok:true.
        let root_json = fixture.run(&["root", "--json"]);
        assert_eq!(root_json.code, 0, "{}", root_json.combined());
        assert!(
            root_json.stdout.contains("\"command\":\"root\"")
                && root_json.stdout.contains("\"ok\":true"),
            "{}",
            root_json.stdout
        );
    }

    // A bad command line is an exit-2 input error naming the fix (§5.3). Every verb rejects a
    // token outside its grammar — a misspelled `check --run-command` never silently skips the
    // liveness run, nor `invariants --touchng` return the unscoped list, nor `serve --bogus`
    // serve; `--freeze` baselines alone, never beside a liveness run or `--only` it would skip;
    // `--undercover` is an `init`-only flag (§3.5); a valued flag given twice is refused, never
    // half-read.
    #[test]
    fn bad_command_lines_exit_2() {
        let fixture = built();
        for (args, says) in [
            (
                &["check", "--run-command"][..],
                "unexpected argument \"--run-command\"; usage: stele check",
            ),
            (&["check", "--undercover"], "usage: stele check"),
            (&["emit", "--undercover"], "usage: stele emit"),
            (&["nodes", "--undercover"], "usage: stele nodes"),
            (&["invariants", "--touchng", "x"], "usage: stele invariants"),
            (&["invariants", "--touching=x"], "usage: stele invariants"),
            (&["hazards", "--nod", "x"], "usage: stele hazards"),
            (&["node", "apps/web", "x"], "unexpected argument \"x\""),
            (&["root", "x"], "usage: stele root"),
            (
                &["serve", "--bogus"],
                "unexpected argument \"--bogus\"; usage: stele serve",
            ),
            (
                &["check", "--freeze", "--run-commands"],
                "--freeze takes no other flag",
            ),
            (
                &["check", "--only", "liveness", "--freeze"],
                "--freeze takes no other flag",
            ),
            (&[], "usage: stele root | node <id>"),
            (&["bogus"], "unknown command: \"bogus\""),
            (&["blame"], "usage: stele blame <node-id>/<slug>"),
            (
                &["check", "--only", "vibes"],
                "unknown --only class \"vibes\"",
            ),
            (&["check", "--only"], "--only requires a class argument"),
            (
                &["nodes", "--kind", "contianer"],
                "unknown --kind \"contianer\"; expected one of adr|anchor|component|container|system",
            ),
            (
                &["check", "--only", "budget", "--only", "referential"],
                "unexpected argument \"--only\"",
            ),
            (
                &["unfold", "apps/web", "--depth", "0"],
                "positive integer, got \"0\"",
            ),
        ] {
            let out = fixture.run(args);
            assert_eq!(out.code, 2, "{args:?}: {}", out.combined());
            assert!(out.stderr.contains(says), "{args:?}: {}", out.combined());
        }
    }

    // A non-UTF-8 argument is a bad flag (exit 2, one `--json` envelope), never a panic (101)
    // nor a lossy path that matches nothing (exit 0).
    #[cfg(unix)]
    #[test]
    fn non_utf8_arguments_exit_2() {
        let fixture = built();
        let bad = OsStr::from_bytes(b"src/\xff.rs");
        for args in [&["invariants", "--touching"][..], &["node", "--json"]] {
            let out = common::isolate_git(
                Command::new(common::BIN)
                    .args(&args[..1])
                    .arg(bad)
                    .args(&args[1..])
                    .current_dir(&fixture.root),
            )
            .output()
            .unwrap();
            let (stdout, stderr) = (
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            assert_eq!(out.status.code(), Some(2), "{args:?}: {stdout}{stderr}");
            assert!(
                format!("{stdout}{stderr}").contains("is not valid UTF-8"),
                "{args:?}: {stdout}{stderr}"
            );
        }
    }

    // A graph with no system node (§2.1): `root` has nothing to render (exit 2), `emit` writes no
    // CLAUDE.md shim, and a `--touching` path no node owns surfaces no invariants.
    #[test]
    fn a_graph_without_a_system_node() {
        let fixture = Fixture::bare();
        fixture.write(
            "lib/AGENTS.md",
            "```stele\nkind: container\n```\n\n<!-- @stele --><!-- @end -->\n",
        );
        fixture.commit("a lone container node");
        for verb in ["build", "emit"] {
            let run = fixture.run(&[verb]);
            assert_eq!(run.code, 0, "{verb}: {}", run.combined());
        }
        assert!(!fixture.path("CLAUDE.md").exists() && !fixture.path("lib/CLAUDE.md").exists());
        let root = fixture.run(&["root"]);
        assert_eq!(root.code, 2, "{}", root.combined());
        assert!(
            root.stderr.contains("declares no `kind: system` node"),
            "{}",
            root.stderr
        );
        assert_eq!(
            fixture
                .run(&["invariants", "--touching", "elsewhere"])
                .stdout,
            "invariants (0):\n  (none)\n\n"
        );
    }

    // Every verb runs from the work-tree top level (§3.5), whatever the cwd: from a subdirectory
    // `build`/`check` act on the root lock, never a partial graph rooted at the cwd.
    #[test]
    fn verbs_run_from_the_work_tree_top_level() {
        let fixture = built();
        let lock = fixture.read(".stele/graph.lock");
        for verb in ["build", "check"] {
            let sub = fixture.run_in("apps/web", &[verb]);
            assert_eq!(
                sub.code,
                fixture.run(&[verb]).code,
                "{verb}: {}",
                sub.combined()
            );
        }
        assert_eq!(fixture.read(".stele/graph.lock"), lock);
        assert!(!fixture.path("apps/web/.stele").exists());
    }

    // A path argument keeps its cwd-relative meaning under top-level rooting (§3.5): it is
    // rebased onto the cwd's prefix, `..` included; an absolute path names the same file from
    // any cwd (a symlinked spelling of the tree included) and is folded lexically, an in-tree
    // symlink scoping by its own location, never its target; one escaping the tree is exit 2.
    #[test]
    fn touching_paths_resolve_against_the_cwd() {
        let fixture = built();
        let at = |rel: &str| fixture.path(rel).to_str().unwrap().to_owned();
        symlink(temp_dir(), fixture.path("apps/web/lib/billing/ext")).unwrap();
        symlink("apps/web/lib/billing", fixture.path("alias")).unwrap();
        for (dir, path, owned) in [
            ("apps/web/lib", "billing".into(), true),
            ("apps/web/lib/store", "../billing/x.ex".into(), true),
            ("apps/web/lib/store", at("apps/web/lib/billing/x.ex"), true),
            ("", at("apps/web/lib/billing/ext/f.rs"), true),
            ("", at("nope/../apps/web/lib/billing/x.ex"), true),
            ("", at("alias/x.ex"), false),
            ("", "alias/x.ex".into(), false),
        ] {
            let out = fixture.run_in(dir, &["invariants", "--touching", &path]);
            assert_eq!(
                (
                    out.code,
                    out.stdout.contains("apps/web/lib/billing · refund-cap")
                ),
                (0, owned),
                "{dir} {path}: {}",
                out.combined()
            );
        }
        for path in ["/".into(), at("nope/../../.."), "../x".into()] {
            let outside = fixture.run(&["invariants", "--touching", &path]);
            assert_eq!(outside.code, 2, "{path}: {}", outside.combined());
            assert!(
                outside.stderr.contains("outside the work tree"),
                "{}",
                outside.combined()
            );
        }
    }

    // Probe 11 — `stele --version` prints `stele <CARGO_PKG_VERSION>` to stdout and exits 0
    // WITHOUT a lock or git repo (scripts/install.sh calls it to confirm the landed binary
    // runs). The bare `Fixture` is a git repo with no lock; the flag must short-circuit
    // before any lock/repo gate.
    #[test]
    fn version_flag_prints_version_without_a_lock() {
        let expected = format!("stele {}\n", env!("CARGO_PKG_VERSION"));
        let fixture = Fixture::bare();
        for flag in ["--version", "-V"] {
            let out = fixture.run(&[flag]);
            assert_eq!(out.code, 0, "{}", out.combined());
            assert_eq!(out.stdout, expected, "{flag}: {}", out.combined());
        }
    }
}
