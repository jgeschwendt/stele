//! Lockfile byte-contract tests (SPEC §3.2): build determinism, the
//! serialize→parse→serialize round-trip fixpoint over adversarial strings, and
//! the canonical key order on a real acme build.

mod common;

#[cfg(test)]
mod tests {
    use crate::common::Fixture;
    use std::collections::BTreeMap;
    use std::fs::set_permissions;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use stele::emit::render_region;
    use stele::lock::{self, Lock};
    use stele::model::{Allow, Claim, ClaimKind, Edges, Graph, Node, NodeKind, Verified};

    const LOCK_PATH: &str = ".stele/graph.lock";

    // ─── determinism ──────────────────────────────────────────────────────────────

    // Two consecutive builds of identical sources produce byte-identical locks
    // (§3.2 canonical serialization is a pure function of the graph). The second build lands a
    // fresh file, never inheriting a read-only lock's mode.
    #[test]
    fn build_is_deterministic_across_runs() {
        let fixture = Fixture::acme();
        let mode = |rel| fixture.path(rel).metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(fixture.run(&["build"]).code, 0);
        let first = fixture.read(LOCK_PATH);
        set_permissions(fixture.path(LOCK_PATH), PermissionsExt::from_mode(0o444)).unwrap();
        assert_eq!(fixture.run(&["build"]).code, 0);
        let second = fixture.read(LOCK_PATH);
        assert_eq!(first, second, "second build diverged from the first");
        fixture.write("fresh", "");
        assert_eq!(mode(LOCK_PATH), mode("fresh"));
    }

    // A freshly built lock survives a check against itself: the on-disk bytes equal
    // the canonical serialization of the rebuilt graph (§5.1 byte-compare).
    #[test]
    fn check_matches_a_freshly_built_lock() {
        let fixture = Fixture::acme();
        assert_eq!(fixture.run(&["build"]).code, 0);
        let check = fixture.run(&["check"]);
        assert_eq!(check.code, 0, "{}", check.combined());
    }

    // ─── round-trip fixpoint over adversarial strings ─────────────────────────────

    // serialize → parse → serialize reaches a fixpoint on a graph that exercises
    // every escaping path: raw non-ASCII, named escapes, a C0 control, empty
    // containers, null scalars, and a present-vs-absent `verified` watermark (§3.2).
    #[test]
    fn round_trip_is_a_fixpoint() {
        let lock = Lock::from_graph(&adversarial_graph());
        let once = lock::to_canonical_string(&lock);
        let mut reparsed = lock::parse_lock(&once).expect("canonical output must re-parse");
        // A committed lock lacking every node carries no watermark over (§4.5).
        reparsed.carry_over_verified(&lock::parse_lock("{\"version\": 3}").unwrap());
        let twice = lock::to_canonical_string(&reparsed);
        assert_eq!(once, twice, "serialization is not a fixpoint");
    }

    // The canonical byte invariants (§3.2): exactly one trailing LF, no trailing
    // whitespace on any line, named escapes used, C0 controls as \u00xx,
    // non-ASCII emitted raw (never \u-escaped), and a u64 budget saturating at i64.
    #[test]
    fn canonical_bytes_obey_the_escaping_contract() {
        let out = lock::to_canonical_string(&Lock::from_graph(&adversarial_graph()));

        assert!(out.ends_with('\n'), "missing trailing LF");
        assert!(!out.ends_with("\n\n"), "more than one trailing LF");
        for line in out.split('\n') {
            assert_eq!(
                line,
                line.trim_end(),
                "trailing whitespace on line {line:?}"
            );
        }

        for named in ["\\b", "\\f", "\\n", "\\r", "\\t"] {
            assert!(out.contains(named), "{named} not used");
        }
        assert!(out.contains("\\\""), "quote not escaped");
        assert!(out.contains("\\\\"), "backslash not escaped");
        assert!(out.contains("\\u0001"), "C0 control not escaped as \\u00xx");
        assert!(out.contains('é') && out.contains('世'), "non-ASCII not raw");
        assert!(!out.contains("\\u00e9"), "non-ASCII was \\u-escaped");
        assert!(
            out.contains(&format!("\"budget\": {}", i64::MAX)),
            "a budget past i64 must saturate, not wrap"
        );
    }

    // ─── canonical key order on real acme output ──────────────────────────────────

    // The on-disk acme lock sorts every object's keys by Unicode scalar value
    // (§3.2): top-level adrs < landmarks < nodes < version, and the first node
    // object's fields budget < claims < commands < contains < declared < extracted
    // < id < kind < purpose < source.
    #[test]
    fn acme_lock_has_canonical_key_order() {
        let fixture = Fixture::acme();
        assert_eq!(fixture.run(&["build"]).code, 0);
        let lock = fixture.read(LOCK_PATH);

        assert_in_order(
            &lock,
            &["\"adrs\"", "\"landmarks\"", "\"nodes\"", "\"version\""],
        );
        assert_in_order(
            &lock,
            &[
                "\"budget\"",
                "\"claims\"",
                "\"commands\"",
                "\"contains\"",
                "\"declared\"",
                "\"extracted\"",
                "\"id\"",
                "\"kind\"",
                "\"purpose\"",
                "\"source\"",
            ],
        );
    }

    // contains[] is tree-derived at build (§3.2): the system node contains its direct
    // children, and a deeper node is contained by its nearest ancestor, not the root.
    #[test]
    fn acme_lock_derives_the_containment_tree() {
        let fixture = Fixture::acme();
        assert_eq!(fixture.run(&["build"]).code, 0);
        let lock = lock::parse_lock(&fixture.read(LOCK_PATH)).expect("acme lock parses");

        assert_eq!(
            lock.nodes["/"].contains,
            vec!["apps/web", "apps/worker", "packages/shared"],
        );
        assert_eq!(
            lock.nodes["apps/web"].contains,
            vec!["apps/web/lib/billing", "apps/web/lib/store"],
        );
        assert_eq!(
            lock.nodes["apps/web/lib/billing"].contains,
            Vec::<String>::new()
        );
    }

    // A one-char id ties the system id `/` on length; the real ancestor still wins, so
    // `A/b` nests under `A` whatever the tracked-file order — and component `A` routes to it.
    #[test]
    fn one_char_parent_outranks_the_system_node() {
        let fixture = Fixture::bare();
        for (path, kind) in [("", "system"), ("A/", "component"), ("A/b/", "component")] {
            fixture.write(
                &format!("{path}AGENTS.md"),
                &format!("```stele\nkind: {kind}\n```\n"),
            );
        }
        fixture.commit("init");
        assert_eq!(fixture.run(&["build"]).code, 0);
        let lock = lock::parse_lock(&fixture.read(LOCK_PATH)).unwrap();
        assert_eq!(lock.nodes["A"].contains, vec!["A/b"]);
        let region = render_region(&lock, &lock.nodes["A"]);
        assert!(
            region.contains("## Router") && region.contains("`stele unfold A/b`"),
            "{region}"
        );
    }

    // build stamps a non-null structural digest (§4.5) on a resolved claim in a
    // parseable language: acme's billing/refund-cap binds `changeset/2` in refund.ex
    // (elixir), so its `verified.digest` is a 64-hex sha256, never null.
    #[test]
    fn acme_lock_stamps_a_structural_digest_on_a_resolved_claim() {
        let fixture = Fixture::acme();
        assert_eq!(fixture.run(&["build"]).code, 0);
        let lock = lock::parse_lock(&fixture.read(LOCK_PATH)).expect("acme lock parses");

        let claim = lock.nodes["apps/web/lib/billing"]
            .claims
            .iter()
            .find(|candidate| candidate.id == "refund-cap")
            .expect("billing declares refund-cap");
        let digest = claim
            .verified
            .as_ref()
            .expect("resolved claim carries a verified watermark")
            .digest
            .as_ref()
            .expect("elixir is parseable, so digest is non-null");
        assert_eq!(
            digest.len(),
            64,
            "digest is not a sha256 hex string: {digest}"
        );
        assert!(
            digest
                .chars()
                .all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch)),
            "digest is not lowercase hex: {digest}"
        );
    }

    // ─── fixtures & helpers ───────────────────────────────────────────────────────

    /// Assert each needle appears, and in the given order, by first occurrence.
    fn assert_in_order(haystack: &str, needles: &[&str]) {
        let mut cursor = 0;
        for needle in needles {
            let at = haystack
                .split_at_checked(cursor)
                .and_then(|(_, rest)| rest.find(needle))
                .map_or_else(
                    || panic!("missing {needle}"),
                    |offset| cursor.saturating_add(offset),
                );
            cursor = at.saturating_add(needle.len());
        }
    }

    /// A two-node graph whose scalars exercise every serialization path.
    fn adversarial_graph() -> Graph {
        let root = {
            let commands = BTreeMap::from([(
                "test".to_owned(),
                "echo \"line1\nline2\"\ttrailing".to_owned(),
            )]);
            Node {
                kind: NodeKind::System,
                id: "/".to_owned(),
                // Quote, backslash, every named escape, a C0 control, and non-ASCII in one string.
                purpose: Some(
                    "quote \" back \\ \u{08}\u{0c}\n\r\t ctrl \u{01} unicode é 世 🚀".to_owned(),
                ),
                commands,
                invariants: vec![Claim::authored(
                    ClaimKind::Invariant,
                    "money is integer cents — never a float".to_owned(),
                    "※ money-type".to_owned(),
                    Some("packages/shared/test/money.test.ts".to_owned()),
                    "money-type".to_owned(),
                )],
                hazards: Vec::new(),
                edges: Edges {
                    depends: Vec::new(),
                    decided_by: vec!["§ 0007".to_owned()],
                    allow: Vec::new(),
                },
                budget: Some(u64::MAX),
                source: PathBuf::from("AGENTS.md"),
                extracted_imports: Vec::new(),
                contains: Vec::new(),
            }
        };
        let child = {
            let mut claim = Claim::authored(
                ClaimKind::Hazard,
                "webhook handler must not write inside the verification transaction".to_owned(),
                "※ webhook-verify".to_owned(),
                None,
                "webhook-verify".to_owned(),
            );
            // A stamped watermark round-trips through the present-`verified` path.
            claim.verified = Some(Verified {
                sha: "e3f19ac".to_owned(),
                digest: Some("a17d".to_owned()),
            });
            Node {
                kind: NodeKind::Component,
                id: "apps/web".to_owned(),
                purpose: None,
                commands: BTreeMap::new(),
                invariants: Vec::new(),
                hazards: vec![claim],
                edges: Edges {
                    depends: vec!["packages/shared".to_owned()],
                    decided_by: Vec::new(),
                    allow: vec![Allow {
                        edge: "packages/shared".to_owned(),
                        reason: "dynamic dispatch the extractor cannot see".to_owned(),
                    }],
                },
                budget: None,
                source: PathBuf::from("apps/web/AGENTS.md"),
                extracted_imports: Vec::new(),
                contains: Vec::new(),
            }
        };
        let mut graph = Graph::default();
        graph.insert(root).unwrap();
        graph.insert(child).unwrap();
        graph
    }
}
