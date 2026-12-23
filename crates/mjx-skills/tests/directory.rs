use mjx_skills::Catalog;
use std::{fs, path::Path};

fn skill(root: &Path, name: &str, deps: &str, body: &str) {
    let path = root.join(name);
    fs::create_dir_all(&path).unwrap();
    fs::write(path.join("SKILL.md"), format!("---\nname: {name}\ndescription: Fixture\nmetadata:\n  mjx-requires: '{deps}'\n---\n{body}")).unwrap();
}

#[test]
fn load_rechecks_the_entire_lock_but_not_unselected_packages() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    skill(root, "review", "check", "Review totals");
    skill(root, "check", "", "Check sources");
    skill(root, "unused", "", "Not requested");
    fs::write(root.join("review/run.sh"), "not an instruction").unwrap();
    let catalog = Catalog::discover(root).unwrap();
    assert_eq!(catalog.index().len(), 3);
    let pins = catalog.resolve(&["review"]).unwrap();
    fs::remove_file(root.join("unused/SKILL.md")).unwrap();
    let bodies = Catalog::load_locked(root, &["review"], &pins).unwrap();
    assert_eq!(bodies, ["Check sources", "Review totals"]);
    let docs = Catalog::documents_locked(root, &["review"], &pins).unwrap();
    assert_eq!(docs.len(), 2);
    assert_eq!(
        docs[0],
        fs::read_to_string(root.join("check/SKILL.md")).unwrap()
    );
    assert_eq!(
        docs[1],
        fs::read_to_string(root.join("review/SKILL.md")).unwrap()
    );
    assert!(Catalog::load_locked(root, &["review"], &pins[1..]).is_err());
    assert!(Catalog::load_locked(root, &["check"], &pins).is_err());
    skill(root, "check", "", "Changed since approval");
    assert!(Catalog::load_locked(root, &["review"], &pins).is_err());
}

#[test]
fn rejects_oversize_or_forged_package_names() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    skill(root, "review", "", "Review totals");
    let mut pins = Catalog::discover(root)
        .unwrap()
        .resolve(&["review"])
        .unwrap();
    pins[0].name = "../outside".into();
    assert!(Catalog::load_locked(root, &["review"], &pins).is_err());
    skill(root, "review", "", &"x".repeat(256 * 1024));
    assert!(Catalog::discover(root).is_err());
}

#[cfg(unix)]
#[test]
fn refuses_links_at_discovery_and_if_swapped_after_approval() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("skills");
    skill(&root, "review", "", "Review totals");
    let pins = Catalog::discover(&root)
        .unwrap()
        .resolve(&["review"])
        .unwrap();
    let source = root.join("review/SKILL.md");
    let outside = dir.path().join("outside");
    fs::rename(&source, &outside).unwrap();
    symlink(&outside, &source).unwrap();
    assert!(Catalog::discover(&root).is_err());
    assert!(Catalog::load_locked(&root, &["review"], &pins).is_err());
    fs::remove_file(source).unwrap();
    fs::remove_dir(root.join("review")).unwrap();
    symlink(dir.path(), root.join("review")).unwrap();
    assert!(Catalog::discover(&root).is_err());
}
