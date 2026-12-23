use mjx_skills::{Catalog, SkillError};

fn document(name: &str, requires: &str) -> String {
    format!(
        "---\nname: {name}\ndescription: >\n  Check {name}\n  on demand.\nmetadata:\n  version: '1.0'\n  mjx-requires: '{requires}'\n---\nPrivate procedure for {name}.\n"
    )
}

#[test]
fn discovery_does_not_disclose_instructions_and_locks_only_reachable_skills() {
    let mut catalog = Catalog::default();
    for (name, deps) in [
        ("review", "verify, inspect"),
        ("inspect", "base"),
        ("verify", "base"),
        ("base", ""),
        ("unused", "missing"),
    ] {
        catalog.add(name, &document(name, deps)).unwrap();
    }
    assert!(
        !serde_json::to_string(&catalog.index())
            .unwrap()
            .contains("Private procedure")
    );
    let pins = catalog.resolve(&["review", "review"]).unwrap();
    assert_eq!(
        pins.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
        ["base", "inspect", "verify", "review"]
    );
    assert_eq!(pins[0].required_by.as_deref(), Some("inspect"));
    assert_eq!(pins[3].required_by, None);
    assert_eq!(pins[3].version.as_deref(), Some("1.0"));
    assert_eq!(pins[3].digest.len(), 64);
    assert_eq!(
        catalog.instructions(&pins[3]).unwrap(),
        "Private procedure for review.\n"
    );
    let mut changed = Catalog::default();
    changed
        .add(
            "review",
            &(document("review", "verify, inspect") + "Changed"),
        )
        .unwrap();
    assert!(matches!(
        changed.instructions(&pins[3]),
        Err(SkillError::Changed(_))
    ));
}

#[test]
fn rejects_invalid_or_duplicate_manifests_without_replacing_approved_content() {
    let mut catalog = Catalog::default();
    for name in ["../escape", "-bad", "a--b", "Bad", "bad-", ""] {
        assert!(catalog.add(name, &document(name, "")).is_err());
    }
    assert!(catalog.add("review", &document("other", "")).is_err());
    assert!(
        catalog
            .add("review", &document("review", "../bad"))
            .is_err()
    );
    assert!(
        catalog
            .add("review", "---\nname: review\ndescription: ' '\n---\nbody")
            .is_err()
    );
    assert!(
        catalog
            .add("review", "---\nname: review\ndescription: ok\n---\n")
            .is_err()
    );
    let doc = document("review", "").replace('\n', "\r\n");
    catalog.add("review", &doc).unwrap();
    let locked = catalog.resolve(&["review"]).unwrap();
    assert!(catalog.add("review", &document("review", "other")).is_err());
    assert_eq!(locked, catalog.resolve(&["review"]).unwrap());
}

#[test]
fn missing_or_cyclic_dependencies_block_the_entire_selection() {
    let mut catalog = Catalog::default();
    catalog.add("audit", &document("audit", "verify")).unwrap();
    assert!(
        matches!(catalog.resolve(&["audit"]), Err(SkillError::Missing(name)) if name == "verify")
    );
    catalog.add("verify", &document("verify", "audit")).unwrap();
    assert!(matches!(
        catalog.resolve(&["audit"]),
        Err(SkillError::Cycle(_))
    ));
}
