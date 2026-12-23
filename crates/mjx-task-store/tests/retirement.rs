use mjx_task_store::{
    Checkpoint, Handoff, Outcome, StoreError, TaskKey, TaskWorker, learning::LearningMode,
    workflow::Action,
};

const KEY: TaskKey<'static> = TaskKey {
    owner: "alice",
    bot: "review",
    project: "reports",
    task: "audit",
};

#[tokio::test]
async fn retention_separates_handoff_metadata_from_superseded_lessons() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tasks.sqlite");
    let worker = TaskWorker::open(&path).await.unwrap();
    let task = worker.bind(KEY);
    let sibling = worker.bind(TaskKey {
        task: "other",
        ..KEY
    });
    let intent = |id: &str| Handoff {
        id: id.into(),
        agent: "private-agent".into(),
        session: "private-session".into(),
        bytes: 16,
        revision: 1,
    };
    for scope in [&task, &sibling] {
        scope
            .record("initial", "turn", 0, Checkpoint::default())
            .await
            .unwrap();
        scope.begin_handoff(intent("old")).await.unwrap();
        scope.finish_handoff("old", Outcome::EndTurn).await.unwrap();
    }
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("UPDATE handoffs SET finished=1;
        INSERT INTO lesson_versions(owner,bot,project,task,skill,version,proposal,pins,base,digest,addition,recorded_at)
        VALUES ('alice','review','reports','audit','verify',1,'one','[]','base','old','private',1),
               ('alice','review','reports','audit','verify',2,'one','[]','base','base',NULL,2),
               ('alice','review','reports','audit','active',1,'two','[]','base','active','current',1),
               ('alice','review','reports','other','verify',1,'one','[]','base','old','private',1),
               ('alice','review','reports','other','verify',2,'one','[]','base','base',NULL,2);").unwrap();
    assert!(task.prune_history(Some(0), None).await.is_err());
    assert_eq!(task.prune_history(None, Some(30)).await.unwrap(), (0, 1));
    assert!(
        task.lesson_revision("verify", Some(1))
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        task.last_handoff().await.unwrap().unwrap().intent.session,
        "[expired]"
    );
    assert_eq!(
        sibling.last_handoff().await.unwrap().unwrap().intent,
        intent("old")
    );
    assert!(task.begin_handoff(intent("old")).await.is_err());
    task.begin_handoff(intent("pending")).await.unwrap();
    assert_eq!(task.prune_history(Some(30), None).await.unwrap(), (1, 0));
    assert_eq!(
        task.prune_history(Some(30), Some(30)).await.unwrap(),
        (0, 0)
    );
    worker.shutdown().await.unwrap();
    let worker = TaskWorker::open(&path).await.unwrap();
    let task = worker.bind(KEY);
    assert!(
        task.lesson_revision("verify", Some(1))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        task.lesson_revision("verify", None)
            .await
            .unwrap()
            .unwrap()
            .version,
        2
    );
    assert!(
        task.lesson_revision("active", Some(1))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        worker
            .bind(TaskKey {
                task: "other",
                ..KEY
            })
            .lesson_revision("verify", Some(1))
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        task.last_handoff().await.unwrap().unwrap().intent,
        intent("pending")
    );
    assert_eq!(task.load().await.unwrap().unwrap().0, 1);
    worker.shutdown().await.unwrap();
}

#[tokio::test]
async fn retirement_is_scoped_atomic_and_resists_replayed_creates() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tasks.sqlite");
    let worker = TaskWorker::open(&path).await.unwrap();
    let task = worker.bind(KEY);
    let other = worker.bind(TaskKey {
        task: "other",
        ..KEY
    });
    let old = TaskWorker::open(&path).await.unwrap();
    let stale = old.bind(KEY);
    let private = || Checkpoint {
        objective: "private-canary".into(),
        constraints: vec!["selected".into()],
        ..Checkpoint::default()
    };
    for scope in [&task, &other] {
        scope.record("initial", "turn", 0, private()).await.unwrap();
        scope.record_recall_failure(true).await.unwrap();
    }
    task.begin_handoff(Handoff {
        id: "pending".into(),
        revision: 1,
        agent: "mock".into(),
        session: "session".into(),
        bytes: 12,
    })
    .await
    .unwrap();
    assert!(matches!(
        task.retire_task(1).await,
        Err(StoreError::Conflict)
    ));
    task.finish_handoff("pending", Outcome::Reconciled)
        .await
        .unwrap();
    task.record_edit("fix", "turn", 1, private(), true)
        .await
        .unwrap();
    task.retain_proposal(LearningMode::Suggest, 2, 0)
        .await
        .unwrap();
    task.transition(
        0,
        Action::Start {
            stage: "check".into(),
            verifier: "sha256".into(),
            artifact: [1; 32],
        },
    )
    .await
    .unwrap();
    let uri = "viking://resources/reports/private";
    task.forget_source(uri).await.unwrap();
    assert!(task.retire_task(1).await.is_err());
    assert_eq!(task.load().await.unwrap(), Some((2, private())));
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("CREATE TRIGGER fail_delete BEFORE DELETE ON checkpoints BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
    assert!(task.retire_task(2).await.is_err());
    assert!(task.last_handoff().await.unwrap().is_some());
    assert!(task.workflow().await.unwrap().is_some());
    db.execute_batch("DROP TRIGGER fail_delete").unwrap();
    task.retire_task(2).await.unwrap();
    assert!(stale.record("initial", "turn", 0, private()).await.is_err());
    assert!(stale.record_recall_failure(false).await.is_err());
    old.shutdown().await.unwrap();
    worker.shutdown().await.unwrap();
    let worker = TaskWorker::open(&path).await.unwrap();
    let task = worker.bind(KEY);
    assert!(task.load().await.unwrap().is_none());
    assert!(task.record("new", "t", 0, private()).await.is_err());
    assert_eq!(task.recall_counts().await.unwrap(), (0, 0));
    assert!(task.last_handoff().await.unwrap().is_none());
    assert!(task.workflow().await.unwrap().is_none());
    let sibling = worker.bind(TaskKey {
        task: "other",
        ..KEY
    });
    assert_eq!(sibling.load().await.unwrap(), Some((1, private())));
    assert_eq!(sibling.recall_counts().await.unwrap(), (1, 1));
    assert!(
        sibling
            .visible_sources(vec![uri.into()])
            .await
            .unwrap()
            .is_empty()
    );
    for table in [
        "checkpoint_events",
        "lesson_proposals",
        "lesson_versions",
        "lesson_approvals",
    ] {
        let count: i64 = db
            .query_row(
                &format!("SELECT count(*) FROM {table} WHERE task='audit'"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "{table}");
    }
    worker.shutdown().await.unwrap();
}
