//! The EXAMPLE §8 CI failure gallery, encoded as the behavioral oracle: one test per
//! assertion class. Each copies the acme fixture, applies the §8 mutation, and (where
//! the mutated tree is still buildable) runs `stele build` then `stele check`, asserting
//! the exit code (SPEC §5.3) and the stable, SEMANTIC message fragments the later phases
//! must produce. Ignored until their phase lands (plan Phase D); the ignore reason names
//! the phase that un-ignores them.

mod common;

#[cfg(test)]
mod tests {
    use crate::common::Fixture;

    /// apps/api gets exactly this many uncovered source files in 8.6a (EXAMPLE: "14 files").
    const API_FILE_COUNT: usize = 14;

    /// A `legacy/money.ts` copy whose line 7 duplicates the `money-type` landmark (8.3b).
    const LEGACY_MONEY_TS: &str = "\
// Legacy money helpers retained during the cents migration.
// Predates packages/shared/src/money.ts and should have been deleted.
export type LegacyMoney = {
  readonly cents: number;
  readonly currency: string;
};
// ※ money-type
export function legacyMoney(cents: number): LegacyMoney {
  return { cents, currency: \"usd\" };
}
";

    // 8.1 Structural / violation (forward): apps/web/lib/store imports billing, undeclared.
    #[test]
    fn gallery_8_1_structural_forward_violation() {
        let fixture = Fixture::acme();
        fixture.insert_line_at(
            "apps/web/lib/store/subscription.ex",
            9,
            "  alias AcmeWeb.Billing.Charge",
        );
        fixture.commit("store imports billing (undeclared edge)");

        assert_eq!(
            fixture.run(&["build"]).code,
            0,
            "mutated tree must still build"
        );
        let check = fixture.run(&["check"]);
        let out = check.combined();
        assert_eq!(check.code, 1, "{out}");
        assert!(out.contains("structural"), "{out}");
        assert!(
            out.contains("apps/web/lib/store imports apps/web/lib/billing"),
            "{out}"
        );
        assert!(out.contains("edge not declared"), "{out}");
        // `--json` carries each location as `{file, line}` (§5.3).
        let json = fixture.run(&["check", "--json"]).stdout;
        assert!(
            json.contains("{\"file\":\"apps/web/lib/store/subscription.ex\",\"line\":9}"),
            "{json}"
        );
    }

    // 8.2 Structural / vestigial (reverse): billing declares depends on store, but no longer
    // imports it.
    #[test]
    fn gallery_8_2_structural_reverse_vestigial() {
        let fixture = Fixture::acme();
        fixture.delete_line_containing(
            "apps/web/lib/billing/charge.ex",
            "alias AcmeStore.Subscription",
        );
        fixture.commit("billing stops importing store");

        assert_eq!(
            fixture.run(&["build"]).code,
            0,
            "mutated tree must still build"
        );
        let check = fixture.run(&["check"]);
        let out = check.combined();
        assert_eq!(check.code, 1, "{out}");
        assert!(out.contains("structural"), "{out}");
        assert!(out.contains("no import found"), "{out}");
    }

    // 8.3 Referential: (a) a renamed landmark comment leaves ※ refund-cap unresolved;
    // (b) a copy-paste refactor duplicates the money-type landmark (cardinality 2). Beyond
    // the gallery, every other §4.1 sub-check fires once: (a) for `<path>#<symbol>` anchors
    // (0 and >1 definitions), (c) a superseded ADR, (d) an untracked enforced_by, (e) a
    // claim comment whose abbreviation a twin `billing` node makes ambiguous.
    #[test]
    fn gallery_8_3_referential() {
        let fixture = Fixture::acme();
        fixture.replace(
            "apps/web/lib/billing/refund.ex",
            "※ refund-cap",
            "※ refund-cap-v2",
        );
        fixture.write("packages/shared/src/legacy/money.ts", LEGACY_MONEY_TS);
        fixture.write(
            "packages/shared/src/dup.ts",
            "export function dup() {}\nexport function dup() {}\n// ⊨ billing/refund-cap\n",
        );
        fixture.write(
            "packages/billing/AGENTS.md",
            "# billing\n\n```stele\nkind: container\npurpose: twin final segment\n```\n",
        );
        fixture.replace(
            "AGENTS.md",
            "invariants:\n",
            "invariants:\n  - claim: one dup\n    anchor: packages/shared/src/dup.ts#dup\n  \
         - claim: one gone\n    anchor: packages/shared/src/dup.ts#gone\n",
        );
        fixture.replace("AGENTS.md", "money.test.ts", "missing.test.ts");
        fixture.replace("adr/0007-integer-cents.md", "Accepted", "Superseded");
        fixture.commit("rename refund-cap landmark; duplicate money-type in a legacy copy");

        assert_eq!(
            fixture.run(&["build"]).code,
            0,
            "mutated tree must still build"
        );
        let check = fixture.run(&["check"]);
        let out = check.combined();
        assert_eq!(check.code, 1, "{out}");
        for fragment in [
            "unresolved (0 occurrences",
            "cardinality 2",
            "ambiguous (>1 definitions of \"dup\"",
            "unresolved (0 definitions of \"gone\"",
            "names a superseded ADR",
            "missing.test.ts is not a VCS-tracked file",
            "⊨ billing/refund-cap is an ambiguous abbreviation",
        ] {
            assert!(out.contains(fragment), "{fragment}\n{out}");
        }
    }

    // 8.4 Freshness: a semantic edit INSIDE changeset/2 (the digested region) with the claim
    // untouched. The baseline build stamps verified {sha, digest}; the edit then lands
    // WITHOUT a rebuild, so `check` recomputes the region digest and sees it drift (§4.5).
    #[test]
    fn gallery_8_4_freshness_digest_drift() {
        let fixture = Fixture::acme();
        // Baseline: stamp the clean digest of changeset/2 for the refund-cap claim.
        assert_eq!(fixture.run(&["build"]).code, 0);
        fixture.commit("baseline graph.lock");

        // The region changes; the claim comment does not. No rebuild re-affirms it.
        fixture.replace(
            "apps/web/lib/billing/refund.ex",
            "|> cast(attrs, @castable_fields)",
            "|> cast(attrs, [:amount_cents, :charge_id, :reason])",
        );
        fixture.commit("loosen cap for partial captures");

        let check = fixture.run(&["check"]);
        let out = check.combined();
        assert_eq!(check.code, 1, "{out}");
        assert!(out.contains("digest"), "{out}");
    }

    // 8.5 Budget: one mutation — a style guide pasted after the root's generated region —
    // trips BOTH budget classes the EXAMPLE §8.5 oracle emits (SPEC §4.4):
    //   budget[codex]: the root→leaf concatenation chain overflows the 32 KiB byte cap
    //                  (`project_doc_max_bytes`), which Codex silently truncates;
    //   budget[node]:  the root node renders past its declared budget (900) in tokens.
    // The pasted block is sized PAST the 32 KiB codex cap: the clean fixture root chain is
    // only ~3.2 KiB, so a token-sized block would trip the node budget alone and never the
    // codex byte cap — the codex class needs a chain that actually overflows on bytes.
    #[test]
    fn gallery_8_5_budget() {
        // `codex` byte cap (`project_doc_max_bytes`, SPEC §4.4). The block clears it so the
        // root→leaf chain overflows on bytes, not only the node budget on tokens.
        const CODEX_CAP_BYTES: usize = 32 * 1024;

        let fixture = Fixture::acme();
        let paragraph = "Prefer explicit names over clever abbreviations; keep functions small \
        and single-purpose; alphabetize imports; never leave a commented-out block in the \
        tree; write the test before the fix whenever the bug is reproducible at all. ";
        let mut prose = String::from("\n## Style notes\n\n");
        while prose.len() <= CODEX_CAP_BYTES {
            prose.push_str(paragraph);
        }
        fixture.append("AGENTS.md", &prose);
        fixture.commit("paste a style guide into the root free-prose area");

        assert_eq!(
            fixture.run(&["build"]).code,
            0,
            "mutated tree must still build"
        );
        let check = fixture.run(&["check"]);
        let out = check.combined();
        assert_eq!(check.code, 1, "{out}");
        assert!(out.contains("budget"), "{out}");
        // budget[codex]: the root→leaf chain overflows the byte cap named by its config key.
        assert!(out.contains("codex"), "{out}");
        assert!(out.contains("project_doc_max_bytes"), "{out}");
        // budget[node]: the root node's declared budget, now overflowed by the prose block.
        assert!(out.contains("900"), "{out}");
        // `--json` keeps the class `budget` and carries the profile as a message tag (§5.3).
        let json = fixture.run(&["check", "--json"]).stdout;
        assert!(json.contains("\"[codex] root chain"), "{json}");
    }

    // 8.6a Exhaustiveness: a new apps/api/ directory with 14 files and no AGENTS.md is
    // covered by no node. So is a new top-level tools/ — reported within the depth D, where
    // apps/api, reached through the apps/ pass-through, is reported regardless of D.
    #[test]
    fn gallery_8_6a_exhaustiveness_uncovered_dir() {
        let fixture = Fixture::acme();
        for i in 1..=API_FILE_COUNT {
            fixture.write(
                &format!("apps/api/lib/api/endpoint_{i}.ex"),
                &format!("defmodule AcmeApi.Endpoint{i} do\n  def call(conn), do: conn\nend\n"),
            );
        }
        fixture.write("tools/release.sh", "echo release\n");
        fixture.commit("add apps/api with 14 uncovered source files, and tools/");

        assert_eq!(
            fixture.run(&["build"]).code,
            0,
            "mutated tree must still build"
        );
        let check = fixture.run(&["check"]);
        let out = check.combined();
        assert_eq!(check.code, 1, "{out}");
        assert!(out.contains("exhaustiveness"), "{out}");
        assert!(out.contains("apps/api"), "{out}");
        assert!(out.contains("tools (1 file)"), "{out}");

        // D = 0 drops the top-level tools/, never the pass-through's apps/api.
        fixture.write(".stele/config.toml", "[exhaustiveness]\ndepth = 0\n");
        let shallow = fixture.run(&["check", "--only", "exhaustiveness"]);
        let shallow_out = shallow.combined();
        assert_eq!(shallow.code, 1, "{shallow_out}");
        assert!(
            shallow_out.contains("apps/api") && !shallow_out.contains("tools"),
            "{shallow_out}"
        );

        // The fix's second branch: an `exhaustiveness.exclude` glob matching the segment.
        fixture.write(
            ".stele/config.toml",
            "[exhaustiveness]\ndepth = 0\nexclude = [\"a?i*\"]\n",
        );
        let excluded = fixture.run(&["check", "--only", "exhaustiveness"]);
        assert_eq!(excluded.code, 0, "{}", excluded.combined());
    }

    // 8.6b Liveness: the db-reset command points at `mix ecto.reset`, whose alias is deleted
    // from mix.exs — the task no longer resolves.
    #[test]
    fn gallery_8_6b_liveness_missing_task() {
        let fixture = Fixture::acme();
        fixture.delete_line_containing("mix.exs", "\"ecto.reset\":");
        fixture.commit("remove the ecto.reset mix alias");

        assert_eq!(
            fixture.run(&["build"]).code,
            0,
            "mutated tree must still build"
        );
        let check = fixture.run(&["check"]);
        let out = check.combined();
        assert_eq!(check.code, 1, "{out}");
        assert!(out.contains("liveness"), "{out}");
        assert!(out.contains("ecto.reset"), "{out}");
    }
}
