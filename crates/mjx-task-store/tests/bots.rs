use mjx_task_store::{BotDefinition, Checkpoint, PromptMode, StoreError, TaskKey, TaskWorker};

const KEY: TaskKey<'static> = TaskKey {
    owner: "alice",
    bot: "reviewer",
    project: "reports",
    task: "audit",
};

fn reviewer() -> BotDefinition {
    BotDefinition {
        name: "Reviewer".into(),
        mode: PromptMode::Override,
        instructions: "Require independent verification.".into(),
        skills: None,
    }
}

#[tokio::test]
async fn edits_and_archive_survive_restart_without_changing_pinned_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tasks.sqlite");
    let worker = TaskWorker::open(&path).await.unwrap();
    let task = worker.bind(KEY);
    let first = task.save_bot(0, reviewer()).await.unwrap();
    assert_eq!(first.revision, 1);
    let mut edit = reviewer();
    edit.mode = PromptMode::Append;
    let second = task.save_bot(1, edit).await.unwrap();
    assert_eq!(second.revision, 2);
    assert!(matches!(
        task.save_bot(1, reviewer()).await,
        Err(StoreError::Conflict)
    ));
    let archived = task.archive_bot(2, true).await.unwrap();
    assert!(archived.archived);
    assert!(task.save_bot(3, reviewer()).await.is_err());
    worker.shutdown().await.unwrap();
    let worker = TaskWorker::open(&path).await.unwrap();
    let other_task = worker.bind(TaskKey {
        task: "other",
        ..KEY
    });
    assert_eq!(other_task.bot(None).await.unwrap().unwrap(), archived);
    assert_eq!(other_task.bot(Some(1)).await.unwrap().unwrap(), first);
    let restored = other_task.archive_bot(3, false).await.unwrap();
    assert_eq!(restored.revision, 4);
    assert!(!restored.archived);
    assert_eq!(restored.definition, second.definition);
    for other in [
        TaskKey {
            owner: "bob",
            ..KEY
        },
        TaskKey {
            project: "other",
            ..KEY
        },
    ] {
        assert!(worker.bind(other).bot(None).await.unwrap().is_none());
    }
    worker.shutdown().await.unwrap();
}

#[tokio::test]
async fn cloning_copies_instructions_not_task_history() {
    let dir = tempfile::tempdir().unwrap();
    let worker = TaskWorker::open(&dir.path().join("tasks.sqlite"))
        .await
        .unwrap();
    let source = worker.bind(KEY);
    source
        .record("pin", "t1", 0, Checkpoint::default())
        .await
        .unwrap();
    source.save_bot(0, reviewer()).await.unwrap();
    let copy = source.clone_bot(1, "Second reviewer".into()).await.unwrap();
    assert_ne!(copy.id, KEY.bot);
    assert_eq!(copy.definition.name, "Second reviewer");
    assert_eq!(copy.definition.instructions, reviewer().instructions);
    let target = worker.bind(TaskKey {
        bot: &copy.id,
        ..KEY
    });
    assert_eq!(target.bot(None).await.unwrap(), Some(copy));
    assert!(target.load().await.unwrap().is_none());
    assert!(source.load().await.unwrap().is_some());
    worker.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_definitions_are_not_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let worker = TaskWorker::open(&dir.path().join("tasks.sqlite"))
        .await
        .unwrap();
    let task = worker.bind(KEY);
    for invalid in [
        BotDefinition {
            name: " ".into(),
            ..reviewer()
        },
        BotDefinition {
            instructions: "".into(),
            ..reviewer()
        },
        BotDefinition {
            mode: PromptMode::Default,
            ..reviewer()
        },
    ] {
        assert!(matches!(
            task.save_bot(0, invalid).await,
            Err(StoreError::InvalidBot)
        ));
    }
    assert!(task.bot(None).await.unwrap().is_none());
    worker.shutdown().await.unwrap();
}
