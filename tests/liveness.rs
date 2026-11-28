//! The liveness class (SPEC §4.6), driven through the real binary on acme-fixture
//! copies. Every declared command is tokenized (POSIX-flavored word-splitting), leading
//! `VAR=value` assignments are dropped, shell operators (`&&`, `||`, `|`, `;`) split it
//! into independently-resolved segments, and each segment's first token resolves on PATH,
//! as a repo-relative executable, or as a task/script/recipe of a detected runner
//! (mix/cargo/just/npm/pnpm/yarn). `--run-commands` additionally executes each command.
//!
//! Runner/tool names resolve host-independently because [`common::Fixture::run`] forces
//! the child PATH through a `stub-bin` of exit-0 stubs (mise, mix, cargo, …), so these
//! probes are identical on a dev box and a bare CI host.

mod common;

#[cfg(test)]
mod tests {
    use crate::common::{BIN, Fixture, isolate_git};
    use serde_json::Value;
    use std::env::{split_paths, var_os};
    use std::fs::{Permissions, set_permissions};
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::process::Command;

    /// Count the `✗ liveness:` finding lines in a `check` render.
    fn liveness_lines(out: &str) -> usize {
        out.lines()
            .filter(|line| line.contains("✗ liveness"))
            .count()
    }

    /// Insert command entries at the head of the root `commands:` map (order is irrelevant
    /// to the graph, so prepending is safe) and commit.
    fn add_root_commands(fixture: &Fixture, entries: &str) {
        fixture.replace("AGENTS.md", "commands:\n", &format!("commands:\n{entries}"));
        fixture.commit("add probe commands");
    }

    // Probe 1 — a clean acme resolves every command: mise (PATH stub), mix builtins
    // (`deps.get`, `test`), and mix aliases (`precommit`, `ecto.reset`). Liveness is clean.
    #[test]
    fn probe1_clean_acme_liveness_is_clean() {
        let fixture = Fixture::acme();
        assert_eq!(fixture.run(&["build"]).code, 0);
        let check = fixture.run(&["check", "--only", "liveness"]);
        let out = check.combined();
        assert_eq!(check.code, 0, "{out}");
        assert_eq!(liveness_lines(&out), 0, "{out}");
    }

    // Probe 2 — deleting the `ecto.reset` mix alias un-resolves `mix ecto.reset` (EXAMPLE
    // 8.6b), through `--only liveness` in isolation from the other classes.
    #[test]
    fn probe2_mix_alias_deletion_unresolves() {
        let fixture = Fixture::acme();
        fixture.delete_line_containing("mix.exs", "\"ecto.reset\":");
        fixture.commit("remove the ecto.reset mix alias");

        assert_eq!(fixture.run(&["build"]).code, 0);
        let check = fixture.run(&["check", "--only", "liveness"]);
        let out = check.combined();
        assert_eq!(check.code, 1, "{out}");
        assert!(out.contains("command / :db-reset"), "{out}");
        assert!(out.contains("`mix ecto.reset`"), "{out}");
        assert!(out.contains("task not found in mix.exs"), "{out}");
        assert_eq!(liveness_lines(&out), 1, "{out}");
    }

    // Probe 3 — a leading `VAR=value` assignment is skipped (so `mix` is seen as the
    // executable), and an unknown mix task is flagged. The `precommit` alias still present
    // means the reason is the task, not the runner.
    #[test]
    fn probe3_env_assignment_skipped_and_unknown_mix_task() {
        let fixture = Fixture::acme();
        add_root_commands(&fixture, "  migrate: MIX_ENV=prod mix nosuchtask\n");

        assert_eq!(fixture.run(&["build"]).code, 0);
        let check = fixture.run(&["check", "--only", "liveness"]);
        let out = check.combined();
        assert_eq!(check.code, 1, "{out}");
        assert!(out.contains("command / :migrate"), "{out}");
        assert!(out.contains("`MIX_ENV=prod mix nosuchtask`"), "{out}");
        assert!(out.contains("task not found in mix.exs"), "{out}");
        assert_eq!(liveness_lines(&out), 1, "{out}");
    }

    // Probe 4 — shell operators split a command into segments resolved independently: only
    // the `mix bogus` segment fails; the `mise install`, `true`, `echo …` and `cat` segments
    // resolve. Quoting and escapes keep `"a\"b"`, `x\;y` and `'c|d'` single words, never
    // split points.
    #[test]
    fn probe4_shell_operators_split_segments() {
        let fixture = Fixture::acme();
        add_root_commands(
            &fixture,
            "  chain: mise install && mix bogus || true; echo \"a\\\"b\" x\\;y 'c|d' | cat\n",
        );

        assert_eq!(fixture.run(&["build"]).code, 0);
        let check = fixture.run(&["check", "--only", "liveness"]);
        let out = check.combined();
        assert_eq!(check.code, 1, "{out}");
        assert!(out.contains("command / :chain → `mix bogus`"), "{out}");
        assert!(out.contains("task not found in mix.exs"), "{out}");
        // Exactly one segment failed — the clean segments do not.
        assert_eq!(liveness_lines(&out), 1, "{out}");
    }

    // Probe 5 — runner variety: npm/yarn scripts (root package.json), cargo subcommands
    // (builtin + `.cargo/config.toml` alias), and just recipes (justfile). The valid tasks
    // resolve; the three missing ones each produce their runner-specific finding.
    #[test]
    fn probe5_runner_variety_npm_cargo_just() {
        let fixture = Fixture::acme();
        fixture.write(
            "package.json",
            "{\n  \"scripts\": { \"build\": \"tsc\", \"lint\": \"eslint .\" }\n}\n",
        );
        fixture.write(
            "Cargo.toml",
            "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        fixture.write(
            ".cargo/config.toml",
            "[alias]\nxtask = \"run --package xtask\"\n",
        );
        fixture.write(
            "justfile",
            "alias b := build\nv := \"1\"\nbuild:\n\techo hi\n@deploy target:\n\techo {{target}}\n",
        );
        add_root_commands(
            &fixture,
            "  js-ok: npm run build\n  \
         js-bad: yarn run missing\n  \
         rs-ok: cargo xtask\n  \
         rs-builtin: cargo build\n  \
         rs-stock: cargo metadata --format-version 1 && cargo b\n  \
         mix-stock: mix local.hex --force && mix deps.unlock --unused\n  \
         rs-bad: cargo frobnicate\n  \
         just-ok: just deploy prod\n  \
         just-alias: just b\n  \
         just-bad: just teardown\n",
        );

        assert_eq!(
            fixture.run(&["build"]).code,
            0,
            "{}",
            fixture.run(&["build"]).combined()
        );
        let check = fixture.run(&["check", "--only", "liveness"]);
        let out = check.combined();
        assert_eq!(check.code, 1, "{out}");
        assert!(
            out.contains("`yarn run missing` — script not found in package.json"),
            "{out}"
        );
        assert!(
            out.contains("`cargo frobnicate` — subcommand not found"),
            "{out}"
        );
        assert!(
            out.contains("`just teardown` — recipe not found in justfile"),
            "{out}"
        );
        // Only the three missing tasks fail; the valid ones (script, alias, builtins, stock
        // cargo/mix subcommands, quiet recipe, recipe alias) resolve.
        assert_eq!(liveness_lines(&out), 3, "{out}");
    }

    // Probe 6 — `--run-commands` executes each command from the repo root. All the stubbed
    // acme commands exit 0; a `false` command exits non-zero and is reported. Resolution
    // alone (without the flag) leaves it clean, proving the flag gates execution.
    #[test]
    fn probe6_run_commands_executes_and_reports_nonzero() {
        let fixture = Fixture::acme();
        add_root_commands(&fixture, "  flake: false\n");
        assert_eq!(fixture.run(&["build"]).code, 0);

        // Resolution only: `false` is on PATH, so nothing fires.
        let resolve = fixture.run(&["check", "--only", "liveness"]);
        assert_eq!(resolve.code, 0, "{}", resolve.combined());

        // With execution: `false` exits 1 and is reported; the stubbed runners exit 0.
        let run = fixture.run(&["check", "--only", "liveness", "--run-commands"]);
        let out = run.combined();
        assert_eq!(run.code, 1, "{out}");
        assert!(
            out.contains("command / :flake → `false` — exited 1"),
            "{out}"
        );
        assert_eq!(liveness_lines(&out), 1, "{out}");
    }

    // P4 (F7) — under `--json --run-commands`, an executed command's stdout must NEVER reach
    // the engine's stdout: the §5.3 single-JSON-object contract must hold. The child output is
    // captured and folded into the finding instead.
    #[test]
    fn probe7_run_commands_json_keeps_stdout_a_single_object() {
        let fixture = Fixture::acme();
        // The child's OUTPUT tokens are computed (`OUT_$((21+21))` → `OUT_42`), so they appear
        // only if the child's output actually leaked — never merely because the command text
        // (which the finding message echoes) contains them. 5000 zeros on stdout ahead of the
        // stdout and stderr tokens overflow the 4096-byte cap, whose kept tail still holds both.
        add_root_commands(
            &fixture,
            "  noisy: sh -c \"printf %05000d 0; echo OUT_$((21+21)); echo ERR_$((21+21)) >&2; exit 3\"\n",
        );
        assert_eq!(fixture.run(&["build"]).code, 0);

        let run = fixture.run(&["check", "--json", "--run-commands"]);
        assert_eq!(run.code, 1, "{}", run.combined());
        // The child's output is captured — it must not corrupt the envelope.
        assert!(
            !run.stdout.contains("OUT_42") && !run.stdout.contains("ERR_42"),
            "child output leaked onto the engine stdout:\n{}",
            run.stdout
        );
        let value: Value = serde_json::from_str(run.stdout.trim())
            .expect("check --json stdout is one JSON object");
        let findings = value["findings"].as_array().expect("findings array");
        assert!(
            findings.iter().any(|finding| finding["message"]
                .as_str()
                .is_some_and(|message| message.contains(":noisy") && message.contains("exited 3"))),
            "the non-zero command must surface as a finding:\n{}",
            run.stdout
        );

        // On the human path (no --json) the captured output folds into the finding detail —
        // preserved, just never on the pure-JSON stdout.
        let human = fixture.run(&["check", "--run-commands"]);
        assert!(
            human.combined().contains("…000") && human.combined().contains("0OUT_42\nERR_42"),
            "captured output must fold into the finding, tail-capped:\n{}",
            human.combined()
        );
    }

    // Probe 8 — shell builtins resolve as rung (a), ahead of PATH (§4.6). `cd` is builtin-only
    // on Linux but ships as `/usr/bin/cd` on macOS, which made resolution platform-dependent —
    // a false liveness finding on CI hosts only. `cd`, `:`, and `.` all resolve on any host
    // (`:`/`.` have no executable file on macOS either, proving the rung is the builtin table,
    // not PATH); a genuinely-missing first token still fires on its own merits.
    #[test]
    fn probe8_shell_builtins_resolve_before_path() {
        let fixture = Fixture::acme();
        // A repo-relative executable for the second `cd … && ./run.sh` segment to resolve.
        fixture.write("run.sh", "#!/bin/sh\nexit 0\n");
        set_permissions(fixture.path("run.sh"), Permissions::from_mode(0o755))
            .expect("chmod run.sh");
        add_root_commands(
            &fixture,
            "  chdir: cd packages/ui && ./run.sh\n  \
         source-env: . ./run.sh\n  \
         noop: \":\"\n  \
         missing: no-such-tool-xyz run\n",
        );
        let build = fixture.run(&["build"]);
        assert_eq!(build.code, 0, "{}", build.combined());
        let check = fixture.run(&["check", "--only", "liveness"]);
        let out = check.combined();
        assert_eq!(check.code, 1, "{out}");
        // Only the genuinely-missing first token fires.
        assert!(
            out.contains(
                "`no-such-tool-xyz run` — not found on PATH or as a repo-relative executable"
            ),
            "{out}"
        );
        // The builtin segments never fire — the `cd` segment above all, the reported bug.
        assert!(
            !out.contains("`cd packages/ui`"),
            "cd fired as a finding:\n{out}"
        );
        assert_eq!(liveness_lines(&out), 1, "{out}");
    }

    // Probe 9 — the POSIX regular built-ins without a Linux executable (`command`, `hash`,
    // `alias`, `jobs`, …) resolve as rung (a) too: on a PATH holding only git, no macOS
    // `/usr/bin/command` shim rescues them.
    #[test]
    fn probe9_regular_builtins_resolve_without_a_path_shim() {
        let fixture = Fixture::bare();
        fixture.write(
            "AGENTS.md",
            "# root\n\n```stele\nkind: system\ncommands:\n  guard: command -v git && hash git\n  \
         job: alias a=b; unalias a; jobs; fg; bg; getopts o v\n```\n",
        );
        fixture.commit("builtins");
        assert_eq!(fixture.run(&["build"]).code, 0);
        let bin = tempfile::tempdir().unwrap();
        let git = split_paths(&var_os("PATH").unwrap())
            .map(|dir| dir.join("git"))
            .find(|git| git.exists())
            .unwrap();
        symlink(git, bin.path().join("git")).unwrap();
        let check = isolate_git(Command::new(BIN).current_dir(fixture.path("")))
            .args(["check", "--only", "liveness"])
            .env("PATH", bin.path())
            .output()
            .unwrap();
        assert!(
            check.status.success(),
            "{}",
            String::from_utf8_lossy(&check.stdout)
        );
    }
}
