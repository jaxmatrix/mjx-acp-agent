use mjx_task_store::{
    Checkpoint, TaskKey, TaskWorker,
    learning::LearningMode::*,
    workflow::{Action, Evidence, Verdict},
};

#[tokio::test]
async fn only_distinct_current_verified_mismatches_seed_a_suggestion() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tasks.sqlite");
    let worker = TaskWorker::open(&path).await.unwrap();
    let key = TaskKey {
        owner: "alice",
        project: "project",
        bot: "reviewer",
        task: "audit",
    };
    let task = worker.bind(key);
    task.record("initial", "t1", 0, Checkpoint::default())
        .await
        .unwrap();
    let begin = |expected| Action::Start {
        stage: "private-file.txt".into(),
        verifier: "sha256".into(),
        artifact: [expected; 32],
    };
    let fail = |attempt: &str, expires_at| {
        Action::Verify(Evidence {
            attempt: attempt.into(),
            stage: "private-file.txt".into(),
            task_revision: 1,
            artifact: [9; 32],
            verifier: "sha256".into(),
            verdict: Verdict::Fail,
            expires_at,
        })
    };
    let first = task.transition(0, begin(1)).await.unwrap();
    task.transition(1, Action::EndTurn).await.unwrap();
    task.transition(2, fail(&first.attempt, i64::MAX))
        .await
        .unwrap();
    task.transition(3, fail(&first.attempt, i64::MAX))
        .await
        .unwrap();
    let other = task.transition(4, begin(2)).await.unwrap();
    task.transition(5, Action::EndTurn).await.unwrap();
    task.transition(6, fail(&other.attempt, i64::MAX))
        .await
        .unwrap();
    let last = task.transition(7, begin(1)).await.unwrap();
    task.transition(8, Action::EndTurn).await.unwrap();
    task.transition(9, fail(&first.attempt, i64::MAX))
        .await
        .unwrap();
    task.transition(10, fail(&last.attempt, 0)).await.unwrap();
    task.transition(11, Action::ArtifactUnavailable)
        .await
        .unwrap();
    assert!(
        task.recurring_failures(Suggest, 1)
            .await
            .unwrap()
            .is_empty()
    );
    task.transition(12, fail(&last.attempt, i64::MAX))
        .await
        .unwrap();
    worker.shutdown().await.unwrap();
    let worker = TaskWorker::open(&path).await.unwrap();
    let task = worker.bind(key);
    assert!(task.recurring_failures(Off, 1).await.unwrap().is_empty());
    let observed =
        serde_json::to_value(task.recurring_failures(Observe, 1).await.unwrap()).unwrap();
    assert_eq!(
        observed,
        serde_json::json!([{"code":"sha256_mismatch","examples":[13,4]}])
    );
    let suggested =
        serde_json::to_value(task.recurring_failures(Suggest, 1).await.unwrap()).unwrap();
    assert_eq!(suggested[0]["examples"], observed[0]["examples"]);
    assert!(
        suggested[0]["addition"]
            .as_str()
            .unwrap()
            .contains("SHA-256")
    );
    assert!(!suggested.to_string().contains("private-file"));
    let other = worker.bind(TaskKey {
        task: "another",
        ..key
    });
    other
        .record("initial", "t1", 0, Checkpoint::default())
        .await
        .unwrap();
    assert!(
        other
            .recurring_failures(Suggest, 1)
            .await
            .unwrap()
            .is_empty()
    );
    let denied = Checkpoint {
        constraints: vec![suggested[0]["addition"].as_str().unwrap().to_owned()],
        ..Checkpoint::default()
    };
    task.record_edit("edit", "t2", 1, denied, true)
        .await
        .unwrap();
    let proposal = task.retain_proposal(Suggest, 2, 0).await.unwrap();
    task.reject_proposal(Suggest, &proposal).await.unwrap();
    assert!(task.recurring_failures(Suggest, 1).await.is_err());
    assert!(
        task.recurring_failures(Suggest, 2)
            .await
            .unwrap()
            .is_empty()
    );
    task.record("clear", "t3", 2, Checkpoint::default())
        .await
        .unwrap();
    for seq in [13, 16] {
        let stage = task.transition(seq, begin(1)).await.unwrap();
        task.transition(seq + 1, Action::EndTurn).await.unwrap();
        let Action::Verify(mut evidence) = fail(&stage.attempt, i64::MAX) else {
            unreachable!()
        };
        evidence.task_revision = 3;
        task.transition(seq + 2, Action::Verify(evidence))
            .await
            .unwrap();
    }
    let suppressed =
        serde_json::to_value(task.recurring_failures(Suggest, 3).await.unwrap()).unwrap();
    assert_eq!(
        suppressed,
        serde_json::json!([{"code":"sha256_mismatch","examples":[19,16]}])
    );
    worker.shutdown().await.unwrap();
}
