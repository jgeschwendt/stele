//! SPEC §7 adoption path, in order: init → build → check --freeze → check. Two starting
//! points — a bare tree the test materializes, and the acme fixture whose hand-authored
//! AGENTS.md files init must leave byte-identical (idempotent, non-destructive). Ignored
//! until the CLI + init land (plan Phase E).

mod common;

#[cfg(test)]
mod tests {
    use crate::common::Fixture;
    use std::fs;

    const ACME_AGENTS: [&str; 6] = [
        "AGENTS.md",
        "apps/web/AGENTS.md",
        "apps/web/lib/billing/AGENTS.md",
        "apps/web/lib/store/AGENTS.md",
        "apps/worker/AGENTS.md",
        "packages/shared/AGENTS.md",
    ];

    // (a) On a bare two-directory tree — with no AGENTS.md at all, then with only prose AGENTS.md
    // files — the full adoption path is green: a proposed node's prose keeps its own region, or
    // gains one after an unterminated last line; a nested blockless file is no proposal and stays
    // byte-identical.
    #[test]
    fn walkthrough_bare_tree_init_build_check() {
        for prose in [false, true] {
            let fixture = Fixture::bare();
            let region = "<!-- @stele --><!-- @end -->\n";
            let lib_notes = "# lib notes\n";
            if prose {
                fixture.write("apps/AGENTS.md", &format!("Apps prose.\n\n{region}"));
                fixture.write("apps/web/lib/AGENTS.md", lib_notes);
                fixture.write("packages/AGENTS.md", "# packages\nshared code");
            }
            fixture.write(
                "apps/web/lib/app.ex",
                "defmodule Acme.App do\n  def hello, do: :world\nend\n",
            );
            fixture.write(
                "apps/web/lib/router.ex",
                "defmodule Acme.Router do\n  def route(_conn), do: :ok\nend\n",
            );
            fixture.write(
                "packages/shared/src/index.ts",
                "export const version = 1;\n",
            );
            fixture.commit("materialize a bare two-directory tree");

            assert_eq!(fixture.run(&["init"]).code, 0);
            if prose {
                let apps = fixture.read("apps/AGENTS.md");
                assert!(
                    apps.starts_with("```stele\nkind: container\n")
                        && apps.ends_with(&format!("```\n\nApps prose.\n\n{region}")),
                    "{apps}"
                );
                let packages = fixture.read("packages/AGENTS.md");
                assert!(
                    packages.starts_with("# packages\n\n```stele\nkind: container\n")
                        && packages.ends_with(&format!("```\n\nshared code\n\n{region}")),
                    "{packages}"
                );
                assert_eq!(fixture.read("apps/web/lib/AGENTS.md"), lib_notes);
            }
            assert_eq!(fixture.run(&["build"]).code, 0);
            assert_eq!(fixture.run(&["check", "--freeze"]).code, 0);
            let check = fixture.run(&["check"]);
            assert_eq!(check.code, 0, "{}", check.combined());
        }
    }

    // (b) On acme, init leaves every existing AGENTS.md byte-identical, then build → check.
    #[test]
    fn walkthrough_init_is_idempotent_on_acme() {
        let fixture = Fixture::acme();
        let before: Vec<String> = ACME_AGENTS.iter().map(|path| fixture.read(path)).collect();

        assert_eq!(fixture.run(&["init"]).code, 0);
        for (path, was) in ACME_AGENTS.iter().zip(&before) {
            assert_eq!(&fixture.read(path), was, "init mutated {path}");
        }

        assert_eq!(fixture.run(&["build"]).code, 0);
        let check = fixture.run(&["check"]);
        assert_eq!(check.code, 0, "{}", check.combined());
    }

    // P2 (F10): `stele init` must NEVER abort mid-scaffold when a proposed target is
    // gitignored. It pre-filters the ignored proposal (skipping it with a notice), scaffolds
    // and stages the rest, and exits 0 — no half-done tree, no orphaned file at the ignored
    // path.
    #[test]
    fn init_skips_a_gitignored_proposal_and_exits_zero() {
        let fixture = Fixture::bare();
        fixture.write("apps/web/app.ex", "defmodule Acme.App do\nend\n");
        fixture.write("vendor/thing.txt", "opaque\n");
        // The container `init` would propose for `vendor/` is gitignored.
        fixture.write(".gitignore", "vendor/AGENTS.md\n");
        fixture.commit("bare tree with a gitignored vendor node target");

        let init = fixture.run(&["init"]);
        assert_eq!(init.code, 0, "init must not abort: {}", init.combined());
        assert!(
            init.stderr.contains("vendor/AGENTS.md") && init.stderr.contains(".gitignore"),
            "expected a skip notice for the ignored target: {}",
            init.combined()
        );
        // The ignored path was never written (no orphaned, unstageable scaffold).
        assert!(
            !fixture.path("vendor/AGENTS.md").exists(),
            "init wrote into a gitignored path"
        );
        // The un-ignored proposals were scaffolded and staged; the tree builds cleanly. (The
        // skipped vendor/ dir stays legitimately uncovered — that is the correct consequence
        // of an untrackable node target, not a scaffolding failure.)
        assert!(fixture.path("AGENTS.md").exists());
        assert!(fixture.path("apps/AGENTS.md").exists());
        assert_eq!(fixture.run(&["build"]).code, 0);
    }

    // `.stele/` is the engine's own home (§4.3 IGNORED_DIRS): its `graph.lock` is VCS-tracked,
    // so it surfaces in the tracked-file listing — but `init` must NEVER propose it as a node.
    // After a build commits the lock, a re-`init` must leave `.stele/AGENTS.md` absent.
    #[test]
    fn init_never_proposes_the_dot_stele_dir_as_a_node() {
        let fixture = Fixture::bare();
        fixture.write("apps/web/app.ex", "defmodule Acme.App do\nend\n");
        fixture.commit("bare tree with one app dir");

        // First init + build lands a tracked .stele/graph.lock, so .stele/ now holds a tracked
        // file and appears in `git ls-files` — the exact condition that used to mis-propose it.
        assert_eq!(fixture.run(&["init"]).code, 0);
        assert_eq!(fixture.run(&["build"]).code, 0);
        fixture.commit("commit the graph lock");
        assert!(
            fixture.path(".stele/graph.lock").exists(),
            "precondition: the lock must be tracked so .stele/ is in the tracked listing"
        );

        let reinit = fixture.run(&["init"]);
        assert_eq!(reinit.code, 0, "{}", reinit.combined());
        assert!(
            !fixture.path(".stele/AGENTS.md").exists(),
            "init proposed .stele/ as a node: {}",
            reinit.combined()
        );
    }

    // `stele init --json` (the sole flag a mutating verb accepts, §5.3) still runs and prints
    // exactly one success envelope to stdout — whether staging succeeds or fails (a held index
    // lock): a failure is a stderr warning naming the `git add` to run by hand, never an abort.
    #[test]
    fn init_json_still_scaffolds_and_prints_one_envelope() {
        for held in [false, true] {
            let fixture = Fixture::bare();
            fixture.write("apps/web/app.ex", "defmodule Acme.App do\nend\n");
            fixture.commit("bare tree for a --json init");
            if held {
                fixture.write(".git/index.lock", "");
            }

            let init = fixture.run(&["init", "--json"]);
            assert_eq!(init.code, 0, "{}", init.combined());
            assert_eq!(
            init.stderr.contains("stele init: `git add` failed: ")
                && init
                    .stderr
                    .contains("stage the scaffold yourself so stele build sees it: git add -- AGENTS.md apps/AGENTS.md"),
            held,
            "{}",
            init.stderr
        );
            let value: serde_json::Value = serde_json::from_str(init.stdout.trim())
                .expect("init --json stdout is one JSON object");
            assert_eq!(value["ok"], true, "{}", init.stdout);
            assert!(
                fixture.path("AGENTS.md").exists() && fixture.path("apps/AGENTS.md").exists(),
                "init --json did not scaffold the expected nodes"
            );
        }
    }

    // A failed `git add` is never reported as staged, and re-running `init` over the still-untracked
    // scaffold leaves it byte-identical (§7: a file already carrying a block is untouched, tracked
    // or not) — never a second skeleton.
    #[test]
    fn init_after_a_failed_stage_neither_claims_it_nor_doubles_the_skeleton() {
        let fixture = Fixture::bare();
        fixture.write("apps/web/app.ex", "defmodule Acme.App do\nend\n");
        fixture.commit("bare tree for a held-index init");
        fixture.write(".git/index.lock", "");

        let init = fixture.run(&["init"]);
        assert_eq!(
            init.stdout.trim(),
            "stele init: scaffolded 2 node(s), unstaged (git add failed)"
        );
        let scaffold = fixture.read("apps/AGENTS.md");
        fs::remove_file(fixture.path(".git/index.lock")).unwrap();
        let reinit = fixture.run(&["init"]);
        assert_eq!(reinit.code, 0, "{}", reinit.combined());
        assert_eq!(fixture.read("apps/AGENTS.md"), scaffold);
        // The rerun stages what the failed add left behind, so a third run proposes nothing.
        assert_eq!(
            reinit.stdout.trim(),
            "stele init: scaffolded 0 node(s), staged for the next stele build"
        );
        assert_eq!(
            fixture.run(&["init"]).stdout.trim(),
            "stele init: scaffolded 0 node(s)"
        );
    }

    // Every git spawn reads stele's paths literally (src/git.rs): a `:c/` directory is no
    // pathspec magic, so `init` stages its scaffold where `git add` once failed on it, and
    // `check-ignore` (which refuses literal mode, so it gets a `./` path) never reads `:c/` as
    // `c/`, which this `.gitignore` names.
    #[test]
    fn init_takes_a_colon_directory_literally() {
        let fixture = Fixture::bare();
        fixture.write("src/lib.rs", "fn a() {}\n");
        fixture.write(":c/z.md", "z\n");
        fixture.write(".gitignore", "c/\n");
        fixture.commit("a colon directory beside an ignored c/");

        let init = fixture.run(&["init"]);
        assert_eq!(init.code, 0, "{}", init.combined());
        assert!(!init.stderr.contains("skipped"), "{}", init.combined());
        assert!(fixture.path(":c/AGENTS.md").exists(), "{}", init.combined());
        assert!(init.stdout.contains("staged"), "{}", init.combined());
        assert!(!init.combined().contains("unstaged"), "{}", init.combined());
    }
}
