use mjx_task_store::{Checkpoint, Handoff, Outcome, StoreError, TaskKey, TaskWorker};

const KEY: TaskKey<'static> = TaskKey {
    owner: "alice",
    project: "reports",
    bot: "review",
    task: "audit",
};

fn intent(id: &str) -> Handoff {
    Handoff {
        id: id.into(),
        revision: 1,
        agent: "mock".into(),
        session: "fresh".into(),
        bytes: 345,
    }
}

#[tokio::test]
async fn interrupted_dispatch_survives_restart_and_blocks_replay_until_reconciled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let worker = TaskWorker::open(&path).await.unwrap();
    let task = worker.bind(KEY);
    task.record("pin", "turn", 0, Checkpoint::default())
        .await
        .unwrap();
    task.begin_handoff(intent("first")).await.unwrap();
    worker.shutdown().await.unwrap();
    let worker = TaskWorker::open(&path).await.unwrap();
    let task = worker.bind(KEY);
    let pending = task.last_handoff().await.unwrap().unwrap();
    assert_eq!(pending.intent, intent("first"));
    assert_eq!(pending.outcome, Outcome::Uncertain);
    let other = worker.bind(TaskKey {
        owner: "bob",
        ..KEY
    });
    assert!(other.last_handoff().await.unwrap().is_none());
    assert!(
        other
            .finish_handoff("first", Outcome::Reconciled)
            .await
            .is_err()
    );
    assert!(matches!(
        task.begin_handoff(intent("second")).await,
        Err(StoreError::Conflict)
    ));
    task.finish_handoff("first", Outcome::Reconciled)
        .await
        .unwrap();
    assert!(task.begin_handoff(intent("first")).await.is_err());
    task.begin_handoff(intent("second")).await.unwrap();
    for _ in 0..2 {
        task.finish_handoff("second", Outcome::EndTurn)
            .await
            .unwrap();
    }
    assert!(
        task.finish_handoff("second", Outcome::Cancelled)
            .await
            .is_err()
    );
    assert_eq!(
        task.last_handoff().await.unwrap().unwrap().outcome,
        Outcome::EndTurn
    );
    worker.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_and_unresolved_checkpoints_cannot_reserve_a_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let worker = TaskWorker::open(&dir.path().join("state.db"))
        .await
        .unwrap();
    let task = worker.bind(KEY);
    assert!(task.begin_handoff(intent("missing")).await.is_err());
    let unsafe_state = Checkpoint {
        unresolved_effects: vec!["check upload".into()],
        ..Default::default()
    };
    task.record("pin", "turn", 0, unsafe_state).await.unwrap();
    assert!(task.begin_handoff(intent("unsafe")).await.is_err());
    task.record("correction", "turn", 1, Checkpoint::default())
        .await
        .unwrap();
    assert!(task.begin_handoff(intent("stale")).await.is_err());
    assert!(task.last_handoff().await.unwrap().is_none());
    worker.shutdown().await.unwrap();
}

#[tokio::test]
async fn simultaneous_intents_have_one_winner() {
    let dir = tempfile::tempdir().unwrap();
    let worker = TaskWorker::open(&dir.path().join("state.db"))
        .await
        .unwrap();
    let task = worker.bind(KEY);
    task.record("pin", "turn", 0, Checkpoint::default())
        .await
        .unwrap();
    let (a, b) = tokio::join!(
        task.begin_handoff(intent("a")),
        task.begin_handoff(intent("b"))
    );
    assert_ne!(a.is_ok(), b.is_ok());
    worker.shutdown().await.unwrap();
}
