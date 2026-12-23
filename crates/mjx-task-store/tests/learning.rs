use mjx_task_store::{Checkpoint, TaskKey, TaskWorker, learning::LearningMode};

const KEY: TaskKey<'static> = TaskKey {
    owner: "alice",
    bot: "reviewer",
    project: "reports",
    task: "audit",
};

fn edit() -> Checkpoint {
    Checkpoint {
        objective: "private-canary".into(),
        constraints: vec![
            "Check totals before approval.".into(),
            "unselected-canary".into(),
        ],
        ..Checkpoint::default()
    }
}

#[tokio::test]
async fn retained_proposal_replays_and_rejection_survives_new_corrections() {
    use LearningMode::*;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tasks.sqlite");
    let worker = TaskWorker::open(&path).await.unwrap();
    let task = worker.bind(KEY);
    task.record("initial", "t1", 0, Checkpoint::default())
        .await
        .unwrap();
    task.record_edit("fix", "t2", 1, edit(), true)
        .await
        .unwrap();
    for mode in [Off, Observe] {
        assert!(task.retain_proposal(mode, 2, 0).await.is_err());
    }
    let id = task.retain_proposal(Suggest, 2, 0).await.unwrap();
    worker.shutdown().await.unwrap();
    let worker = TaskWorker::open(&path).await.unwrap();
    let task = worker.bind(KEY);
    assert_eq!(task.retain_proposal(Suggest, 2, 0).await.unwrap(), id);
    let other = worker.bind(TaskKey {
        task: "other",
        ..KEY
    });
    assert!(other.reject_proposal(Suggest, &id).await.is_err());
    assert!(task.reject_proposal(Observe, &id).await.is_err());
    task.reject_proposal(Suggest, &id).await.unwrap();
    task.reject_proposal(Suggest, &id).await.unwrap();
    worker.shutdown().await.unwrap();
    let worker = TaskWorker::open(&path).await.unwrap();
    let task = worker.bind(KEY);
    assert!(task.review_correction(Suggest, 2, Some(0)).await.is_err());
    let mut moved = edit();
    moved.constraints.swap(0, 1);
    task.record_edit("again", "t3", 2, moved, true)
        .await
        .unwrap();
    assert!(task.retain_proposal(Suggest, 3, 1).await.is_err());
    assert!(task.retain_proposal(Suggest, 2, 1).await.is_err());
    assert_ne!(task.retain_proposal(Suggest, 3, 0).await.unwrap(), id);
    assert!(task.bot(None).await.unwrap().is_none());
    worker.shutdown().await.unwrap();
}

#[tokio::test]
async fn only_explicitly_selected_current_corrections_can_seed_a_draft() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tasks.sqlite");
    let worker = TaskWorker::open(&path).await.unwrap();
    let task = worker.bind(KEY);
    task.record("initial", "turn", 0, Checkpoint::default())
        .await
        .unwrap();
    task.record_edit("fix", "turn2", 1, edit(), true)
        .await
        .unwrap();
    worker.shutdown().await.unwrap();
    let worker = TaskWorker::open(&path).await.unwrap();
    let task = worker.bind(KEY);
    assert_eq!(LearningMode::default(), LearningMode::Off);
    assert!(
        task.review_correction(LearningMode::Off, 2, Some(0))
            .await
            .unwrap()
            .is_none()
    );
    let observe = task
        .review_correction(LearningMode::Observe, 2, Some(0))
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(observe).unwrap(),
        serde_json::json!({"revision":2})
    );
    let draft = task
        .review_correction(LearningMode::Suggest, 2, Some(0))
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(draft).unwrap(),
        serde_json::json!({
            "revision":2, "draft":{"constraint":0,"addition":"Check totals before approval.","status":"pending"}
        })
    );
    assert!(
        task.review_correction(LearningMode::Suggest, 2, Some(2))
            .await
            .is_err()
    );
    for key in [
        TaskKey {
            owner: "bob",
            ..KEY
        },
        TaskKey {
            bot: "other",
            ..KEY
        },
        TaskKey {
            project: "other",
            ..KEY
        },
        TaskKey {
            task: "other",
            ..KEY
        },
    ] {
        assert!(
            worker
                .bind(key)
                .review_correction(LearningMode::Suggest, 2, Some(0))
                .await
                .is_err()
        );
    }
    assert_eq!(task.load().await.unwrap(), Some((2, edit())));
    assert!(task.bot(None).await.unwrap().is_none());
    task.record("ordinary", "turn3", 2, edit()).await.unwrap();
    assert!(
        task.review_correction(LearningMode::Suggest, 2, Some(0))
            .await
            .is_err()
    );
    assert!(
        task.review_correction(LearningMode::Suggest, 3, Some(0))
            .await
            .is_err()
    );
    worker.shutdown().await.unwrap();
}
