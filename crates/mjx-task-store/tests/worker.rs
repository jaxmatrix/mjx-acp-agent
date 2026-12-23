use mjx_task_store::{Checkpoint, StoreError, TaskKey, TaskWorker};

const KEY: TaskKey<'static> = TaskKey {
    owner: "alice",
    bot: "reviewer",
    project: "reports",
    task: "audit",
};

#[tokio::test]
async fn concurrent_edits_have_one_winner_and_shutdown_preserves_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tasks.sqlite");
    let worker = TaskWorker::open(&path).await.unwrap();
    let first = worker.bind(KEY);
    let second = worker.bind(KEY);
    let edit = |name: &str| Checkpoint {
        objective: name.into(),
        ..Default::default()
    };
    let outcomes = tokio::join!(
        first.record("a", "t1", 0, edit("left")),
        second.record("b", "t2", 0, edit("right")),
    );
    let winner = match outcomes {
        (Ok(1), Err(StoreError::Conflict)) => "left",
        (Err(StoreError::Conflict), Ok(1)) => "right",
        other => panic!("expected one committed write: {other:?}"),
    };
    let other = worker.bind(TaskKey {
        owner: "bob",
        ..KEY
    });
    assert_eq!(other.load().await.unwrap(), None);
    worker.shutdown().await.unwrap();
    assert!(matches!(first.load().await, Err(StoreError::Stopped)));
    let restarted = TaskWorker::open(&path).await.unwrap();
    assert_eq!(
        restarted.bind(KEY).load().await.unwrap(),
        Some((1, edit(winner)))
    );
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn opening_an_invalid_path_fails_before_returning_a_handle() {
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(
        TaskWorker::open(dir.path()).await,
        Err(StoreError::Database(_))
    ));
}
