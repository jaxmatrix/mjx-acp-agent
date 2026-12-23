use mjx_skills::Catalog;
use mjx_task_store::{BotDefinition, BotRevision, PromptMode, SkillLock, package::BotPackage};
use serde_json::{Value, json};

fn revision() -> BotRevision {
    BotRevision {
        id: "private-instance-canary".into(),
        revision: 17,
        archived: false,
        definition: BotDefinition {
            name: "Reviewer".into(),
            mode: PromptMode::Append,
            instructions: "Verify the totals".into(),
            skills: None,
        },
    }
}

#[tokio::test]
async fn reviewed_package_installs_a_fresh_bot_without_overwriting_the_recipient() {
    use mjx_task_store::{Checkpoint, TaskKey, TaskWorker};
    let dir = tempfile::tempdir().unwrap();
    let source = TaskWorker::open(&dir.path().join("source.db"))
        .await
        .unwrap();
    let key = TaskKey {
        owner: "alice",
        project: "project-a",
        bot: "original",
        task: "review",
    };
    let original = source.bind(key);
    original
        .record(
            "e",
            "t",
            0,
            Checkpoint {
                objective: "private-canary".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let saved = original.save_bot(0, revision().definition).await.unwrap();
    let bytes = BotPackage::export(&saved, &[]).unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("private-canary"));
    source.shutdown().await.unwrap();
    let path = dir.path().join("recipient.db");
    let worker = TaskWorker::open(&path).await.unwrap();
    let recipient = TaskKey {
        owner: "bob",
        project: "project-b",
        ..key
    };
    let active = worker.bind(recipient);
    let preview = BotPackage::inspect(&bytes).unwrap();
    let digest = preview.digest().to_owned();
    assert!(
        active
            .install_package(preview, "unreviewed", None)
            .await
            .is_err()
    );
    let installed = active
        .install_package(BotPackage::inspect(&bytes).unwrap(), &digest, None)
        .await
        .unwrap();
    assert_ne!(installed.id, key.bot);
    assert_eq!(installed.revision, 1);
    assert_eq!(installed.definition, saved.definition);
    assert!(active.bot(None).await.unwrap().is_none());
    worker.shutdown().await.unwrap();
    let worker = TaskWorker::open(&path).await.unwrap();
    let fresh = worker.bind(TaskKey {
        bot: &installed.id,
        ..recipient
    });
    assert!(fresh.load().await.unwrap().is_none());
    assert!(fresh.last_handoff().await.unwrap().is_none());
    assert!(fresh.workflow().await.unwrap().is_none());
    assert_eq!(fresh.bot(None).await.unwrap(), Some(installed));
    worker.shutdown().await.unwrap();
}

#[tokio::test]
async fn imported_skills_require_matching_local_catalog_approval() {
    use mjx_task_store::{TaskKey, TaskWorker};
    let dir = tempfile::tempdir().unwrap();
    let worker = TaskWorker::open(&dir.path().join("recipient.db"))
        .await
        .unwrap();
    let task = worker.bind(TaskKey {
        owner: "bob",
        project: "reports",
        bot: "existing",
        task: "audit",
    });
    let doc = "---\nname: verify\ndescription: Verify\n---\nCheck totals".to_string();
    let mut catalog = Catalog::default();
    catalog.add("verify", &doc).unwrap();
    let mut source = revision();
    source.definition.skills = Some(SkillLock {
        requested: vec!["verify".into()],
        pins: catalog.resolve(&["verify"]).unwrap(),
    });
    let bytes = BotPackage::export(&source, std::slice::from_ref(&doc)).unwrap();
    let inspect = || BotPackage::inspect(&bytes).unwrap();
    let digest = inspect().digest().to_owned();
    assert!(
        task.install_package(inspect(), &digest, None)
            .await
            .is_err()
    );
    let mut changed = Catalog::default();
    changed.add("verify", &(doc + " altered")).unwrap();
    assert!(
        task.install_package(inspect(), &digest, Some(&changed))
            .await
            .is_err()
    );
    let installed = task
        .install_package(inspect(), &digest, Some(&catalog))
        .await
        .unwrap();
    assert_eq!(installed.definition, source.definition);
    worker.shutdown().await.unwrap();
}

#[test]
fn portable_definition_has_no_local_identity_or_runtime_state() {
    let source = revision();
    let bytes = BotPackage::export(&source, &[]).unwrap();
    let data: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(data["format"], "mjx.bot.v1");
    assert_eq!(
        data["definition"],
        json!({"name":"Reviewer","mode":"append","instructions":"Verify the totals"})
    );
    assert!(!data.to_string().contains("private-instance-canary"));
    let package = BotPackage::inspect(&bytes).unwrap();
    assert_eq!(package.definition(), &source.definition);
    assert_eq!(package.digest().len(), 64);
    assert_eq!(BotPackage::export(&source, &[]).unwrap(), bytes);
}

#[test]
fn rejects_tampering_unknown_fields_unsafe_references_and_oversize_before_install() {
    let bytes = BotPackage::export(&revision(), &[]).unwrap();
    let data: Value = serde_json::from_slice(&bytes).unwrap();
    for (key, value) in [
        ("format", json!("mjx.bot.v2")),
        ("grants", json!(["shell"])),
        ("history", json!(["private"])),
        ("files", json!(["../bad.exe"])),
        ("digest", json!("bad")),
    ] {
        let mut modified = data.clone();
        modified[key] = value;
        assert!(BotPackage::inspect(&serde_json::to_vec(&modified).unwrap()).is_err());
    }
    let mut edited = data;
    edited["definition"]["instructions"] = "Unreviewed".into();
    assert!(BotPackage::inspect(&serde_json::to_vec(&edited).unwrap()).is_err());
    assert!(BotPackage::inspect(&vec![b' '; 1024 * 1024 + 1]).is_err());
    for text in [
        "Read file:///private/x",
        "Use viking://user/alice/memories",
        "Authorization: Bearer fixture-only",
        "Read C:\\Users\\private\\report",
    ] {
        let mut source = revision();
        source.definition.instructions = text.into();
        assert!(BotPackage::export(&source, &[]).is_err());
    }
}

#[test]
fn only_exact_locked_documents_can_travel_and_the_graph_is_recomputed() {
    let mut source = revision();
    let mut catalog = Catalog::default();
    let docs = ["---\nname: base\ndescription: Base\n---\nCheck evidence".to_string(),
        "---\nname: review\ndescription: Review\nmetadata:\n  mjx-requires: base\n---\nReview totals".to_string()];
    catalog.add("base", &docs[0]).unwrap();
    catalog.add("review", &docs[1]).unwrap();
    assert!(BotPackage::export(&source, &docs).is_err());
    source.definition.skills = Some(SkillLock {
        requested: vec!["review".into()],
        pins: catalog.resolve(&["review"]).unwrap(),
    });
    let bytes = BotPackage::export(&source, &docs).unwrap();
    let inspected = BotPackage::inspect(&bytes).unwrap();
    assert_eq!(inspected.definition(), &source.definition);
    assert_eq!(inspected.documents(), docs);
    assert!(BotPackage::export(&source, &docs[1..]).is_err());
    let mut altered = docs.clone();
    altered[0].push_str(" changed");
    assert!(BotPackage::export(&source, &altered).is_err());
    source.definition.skills.as_mut().unwrap().requested = vec!["base".into()];
    assert!(BotPackage::export(&source, &docs).is_err());
}
