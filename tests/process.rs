//! SPEC §5.3 process contract: the exit-code taxonomy. `0` clean, `1` assertion failure
//! ("repo out of spec"), `2` input error (malformed block, duplicate id, unknown lock
//! version, missing lock). Input-error cases land in Phase B (plan step 7); the clean and
//! assertion-failure cases need the assertion suite (Phase D). Ignored until then.

mod common;

#[cfg(test)]
mod tests {
    use crate::common;
    use crate::common::Fixture;
    use std::fs;
    use std::io::{self, Write as _};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::{Command, Stdio};

    // P1 (F9): `stele build` on an UNBORN HEAD (git init → author files → build, no commit
    // yet — the §7 greenfield order) must succeed (exit 0), stamp every claim `verified:null`
    // (no commit to anchor a watermark to), and keep the `--json` stdout a single clean
    // object with the notice on stderr. After the first commit, rebuild → check is green
    // (null-watermark byte-compare consistency).
    #[test]
    fn exit_0_on_build_with_unborn_head() {
        let fixture = Fixture::bare();
        // A claim whose landmark anchor RESOLVES — so it would normally be stamped; on an
        // unborn HEAD it must stay verified:null (no commit to anchor to).
        fixture.write("rules.py", "# ※ greenfield-rule\ndef f():\n    return 1\n");
        fixture.write(
            "AGENTS.md",
            "# proj\n\n```stele\nkind: system\npurpose: greenfield probe\ninvariants:\n\
         \x20 - claim: the rule holds\n    anchor: ※ greenfield-rule\n```\n\n\
         <!-- @stele -->\n<!-- @end -->\n",
        );
        // Stage (so `git ls-files` sees the node) but do NOT commit — HEAD is unborn.
        fixture.stage_all();

        let build = fixture.run(&["build"]);
        assert_eq!(
            build.code,
            0,
            "unborn-HEAD build must exit 0: {}",
            build.combined()
        );
        // The notice is on stderr, so the human/JSON stdout is uncorrupted.
        assert!(
            build.stderr.contains("unborn HEAD"),
            "expected a clean stderr notice: {}",
            build.combined()
        );
        let lock = fixture.read(".stele/graph.lock");
        assert!(
            lock.contains("\"verified\": null"),
            "every claim must stamp verified:null pre-first-commit:\n{lock}"
        );

        // `--json` stdout is exactly one object even with the notice printed.
        let json = fixture.run(&["build", "--json"]);
        assert_eq!(json.code, 0, "{}", json.combined());
        let value: serde_json::Value = serde_json::from_str(json.stdout.trim())
            .expect("build --json stdout is one JSON object");
        assert_eq!(value["ok"], true, "{}", json.stdout);

        // First commit, then rebuild → check is green (null carried over, byte-compare holds).
        fixture.commit("first commit");
        assert_eq!(fixture.run(&["build"]).code, 0);
        let check = fixture.run(&["check"]);
        assert_eq!(check.code, 0, "{}", check.combined());
    }

    // A mutating verb (§5.3 `stele init`) rejects any argument beyond the global `--json`:
    // `stele init --help` is an input error (exit 2) with a usage line, and — the real trap —
    // leaves the tree untouched, never silently running init and scaffolding into a live repo.
    #[test]
    fn exit_2_on_init_with_a_stray_arg_and_writes_nothing() {
        let fixture = Fixture::bare();
        fixture.write("apps/web/app.ex", "defmodule Acme.App do\nend\n");
        fixture.commit("bare tree, no stele nodes yet");

        let init = fixture.run(&["init", "--help"]);
        assert_eq!(init.code, 2, "{}", init.combined());
        assert!(
            init.combined().contains("usage: stele init"),
            "expected a usage line: {}",
            init.combined()
        );
        // No scaffold ran: neither the root system node nor the apps/ container was written.
        assert!(
            !fixture.path("AGENTS.md").exists(),
            "init --help scaffolded the root node"
        );
        assert!(
            !fixture.path("apps/AGENTS.md").exists(),
            "init --help scaffolded a container node"
        );
    }

    // `stele build` and `stele emit` are likewise strict: a stray argument (a mistyped
    // `emit --chek` included) is an input error (exit 2) that aborts BEFORE any write, so
    // neither the committed lock nor a rendered region is touched.
    #[test]
    fn exit_2_on_build_or_emit_with_a_stray_arg_and_writes_nothing() {
        let fixture = Fixture::acme();
        assert_eq!(fixture.run(&["build"]).code, 0);
        for (verb, written) in [("build", ".stele/graph.lock"), ("emit", "AGENTS.md")] {
            let before = fixture.read(written);
            let run = fixture.run(&[verb, "--chek"]);
            assert_eq!(run.code, 2, "{}", run.combined());
            assert!(
                run.combined().contains(&format!("usage: stele {verb}")),
                "expected a usage line: {}",
                run.combined()
            );
            assert_eq!(
                fixture.read(written),
                before,
                "{verb} with a stray arg wrote"
            );
        }
    }

    // Two nodes normalizing to the same id → exit 2 (§2.1): a second AGENTS.md explicitly
    // declares the apps/web id. Likewise an override renaming the root, or claiming `/` for a
    // nested node, or an id outside the lexeme (§2.1); `id: ./` on the root is a no-op.
    #[test]
    fn exit_2_on_duplicate_node_id() {
        for (file, id, code, says) in [
            ("packages/shared/AGENTS.md", "apps/web", 2, "duplicate"),
            ("AGENTS.md", "acme", 2, "the root node's id is always `/`"),
            (
                "packages/shared/AGENTS.md",
                "./",
                2,
                "`/` is reserved for the root node",
            ),
            ("AGENTS.md", "./", 0, ""),
            ("packages/shared/AGENTS.md", "shared lib", 0, ""),
            (
                "packages/shared/AGENTS.md",
                "a|b",
                2,
                "id: id must not contain '|'",
            ),
            (
                "packages/shared/AGENTS.md",
                "\"x\\n<!-- @end -->\"",
                2,
                "id: id must not contain '\\n'",
            ),
        ] {
            let fixture = Fixture::acme();
            let kind = if file == "AGENTS.md" {
                "system"
            } else {
                "container"
            };
            fixture.replace(
                file,
                &format!("kind: {kind}\n"),
                &format!("kind: {kind}\nid: {id}\n"),
            );
            fixture.commit("override an id");
            let build = fixture.run(&["build"]);
            assert_eq!(build.code, code, "{file} {id}: {}", build.combined());
            assert!(build.combined().contains(says), "{}", build.combined());
        }
    }

    // Two `stele` blocks in one file → exit 2 (§3.1 item 1); so is an ADR number past i64 (§2.6).
    #[test]
    fn exit_2_on_two_stele_blocks_or_an_unnumberable_adr() {
        for (file, contents, says) in [
            (
                "apps/worker/AGENTS.md",
                "\n```stele\nkind: container\n```\n",
                "",
            ),
            (
                "adr/99999999999999999999-overflow.md",
                "# overflow\n",
                "ADR number \"99999999999999999999\" is not an integer",
            ),
        ] {
            let fixture = Fixture::acme();
            let mut text = fs::read_to_string(fixture.path(file)).unwrap_or_default();
            text.push_str(contents);
            fixture.write(file, &text);
            fixture.commit("an unbuildable source");
            let build = fixture.run(&["build"]);
            assert_eq!(build.code, 2, "{}", build.combined());
            assert!(build.stderr.contains(says), "{}", build.stderr);
        }
    }

    // Unknown lock `version` → exit 2, never best-effort parse (§3.2).
    #[test]
    fn exit_2_on_unknown_lock_version() {
        let fixture = Fixture::acme();
        fixture.write(
            ".stele/graph.lock",
            "{\n  \"adrs\": {},\n  \"landmarks\": {},\n  \"nodes\": {},\n  \"version\": 99\n}\n",
        );
        fixture.commit("write a lock with an unknown version");

        let check = fixture.run(&["check"]);
        assert_eq!(check.code, 2, "{}", check.combined());
    }

    // A hand-edited lock id outside the id lexeme (a `|`) → exit 2, never rendered raw by
    // emit (§2.1, §3.2 strict parse).
    #[test]
    fn exit_2_on_lock_id_outside_the_lexeme() {
        let fixture = Fixture::acme();
        assert_eq!(fixture.run(&["build"]).code, 0);
        let lock = fixture.read(".stele/graph.lock");
        fixture.write(
            ".stele/graph.lock",
            &lock.replace("\"apps/web\": {", "\"apps/w|eb\": {"),
        );
        fixture.commit("hand-edit a lock id");

        let check = fixture.run(&["check"]);
        assert_eq!(check.code, 2, "{}", check.combined());
        assert!(
            check.combined().contains("apps/w|eb"),
            "{}",
            check.combined()
        );
    }

    // A read command with no committed lock → exit 2 + "run stele build" (§5.3). `build` is
    // the only writer of the lock; check/emit/query refuse without one — and `check` refuses a
    // lock the sources have moved past.
    #[test]
    fn exit_2_without_a_lock_says_run_stele_build() {
        let fixture = Fixture::acme();
        for args in [vec!["check"], vec!["emit"], vec!["node", "apps/web"]] {
            let result = fixture.run(&args);
            let out = result.combined();
            assert_eq!(result.code, 2, "{args:?}: {out}");
            assert!(out.contains("run stele build"), "{args:?}: {out}");
        }
        assert_eq!(fixture.run(&["build"]).code, 0);
        fixture.replace(
            "apps/worker/AGENTS.md",
            "kind: container\n",
            "kind: component\n",
        );
        let stale = fixture.run(&["check"]);
        assert_eq!(stale.code, 2, "{}", stale.combined());
        assert!(
            stale
                .stderr
                .contains("does not match the freshly-built graph; run stele build"),
            "{}",
            stale.stderr
        );
    }

    // Clean acme: build → check → exit 0 (§5.3 "0 success (check clean)").
    #[test]
    fn exit_0_on_clean_acme_build_then_check() {
        let fixture = Fixture::acme();
        assert_eq!(fixture.run(&["build"]).code, 0);
        let check = fixture.run(&["check"]);
        assert_eq!(check.code, 0, "{}", check.combined());
    }

    // A single assertion failure is exit 1, never exit 2 — the "repo out of spec" vs "input
    // error" boundary (§5.3). Uses the 8.2 vestigial violation as a representative failure.
    #[test]
    fn assertion_failure_is_exit_1_not_2() {
        let fixture = Fixture::acme();
        fixture.delete_line_containing(
            "apps/web/lib/billing/charge.ex",
            "alias AcmeStore.Subscription",
        );
        fixture.commit("introduce a single vestigial-edge violation");

        assert_eq!(fixture.run(&["build"]).code, 0);
        let check = fixture.run(&["check"]);
        let out = check.combined();
        assert_eq!(check.code, 1, "{out}");
    }

    // A reader that closes early (`stele root | head -1`) is EPIPE on stdout, not a §5.3
    // internal error: the process ends by SIGPIPE like any Unix filter — no exit 3, no panic
    // text. The read end is dropped before spawn, so the first write fails deterministically.
    // Any OTHER stdout failure still panics in println!, and that panic is the §5.3 internal
    // error: exit 3 with a one-line notice. A full non-blocking socket fails the write with
    // EAGAIN while its peer stays open (no SIGPIPE).
    #[test]
    fn stdout_failure_is_sigpipe_on_epipe_else_exit_3() {
        let fixture = Fixture::acme();
        assert_eq!(fixture.run(&["build"]).code, 0);
        let (reader, writer) = io::pipe().expect("pipe");
        drop(reader);
        let root = |stdout: Stdio| {
            common::isolate_git(
                Command::new(common::BIN)
                    .arg("root")
                    .current_dir(&fixture.root),
            )
            .stdout(stdout)
            .output()
            .expect("spawn stele binary")
        };
        let broken = root(writer.into());
        assert_eq!(broken.status.signal(), Some(13), "{broken:?}");
        assert!(broken.stderr.is_empty(), "{broken:?}");

        let (mut full, _peer) = UnixStream::pair().expect("socketpair");
        full.set_nonblocking(true).expect("non-blocking");
        while full.write(&[0; 4096]).is_ok() {}
        let blocked = root(OwnedFd::from(full).into());
        assert_eq!(blocked.status.code(), Some(3), "{blocked:?}");
        assert!(
            String::from_utf8_lossy(&blocked.stderr)
                .contains("stele: internal error (unexpected panic)"),
            "{blocked:?}"
        );
    }
}
