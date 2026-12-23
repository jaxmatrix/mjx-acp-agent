use mjx_task_store::{
    Checkpoint, StoreError, TaskKey, TaskWorker,
    workflow::{Action, Evidence, Phase, Verdict},
};

const KEY: TaskKey<'static> = TaskKey {
    owner: "alice",
    project: "reports",
    bot: "reviewer",
    task: "audit",
};

fn receipt(attempt: &str) -> Evidence {
    Evidence {
        attempt: attempt.to_owned(),
        stage: "review".into(),
        task_revision: 1,
        artifact: [1; 32],
        verifier: "check".into(),
        verdict: Verdict::Pass,
        expires_at: i64::MAX,
    }
}

fn start() -> Action {
    Action::Start {
        stage: "review".into(),
        verifier: "check".into(),
        artifact: [1; 32],
    }
}

#[tokio::test]
async fn ordered_plan_requires_current_approval_and_advances_once() {
    use mjx_task_store::workflow::Gate;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workflow.db");
    let worker = TaskWorker::open(&path).await.unwrap();
    let task = worker.bind(KEY);
    task.record("pin", "t1", 0, Checkpoint::default())
        .await
        .unwrap();
    let gate = |name: &str, approval| Gate {
        stage: name.into(),
        artifact: [1; 32],
        verifier: "check".into(),
        approval,
    };
    assert!(task.transition(0, Action::StartPlan(vec![])).await.is_err());
    assert!(
        task.transition(
            0,
            Action::StartPlan(vec![gate("review", true), gate("review", false)])
        )
        .await
        .is_err()
    );
    let first = task
        .transition(
            0,
            Action::StartPlan(vec![gate("review", true), gate("publish", false)]),
        )
        .await
        .unwrap();
    task.transition(1, Action::EndTurn).await.unwrap();
    let pending = task
        .transition(2, Action::Verify(receipt(&first.attempt)))
        .await
        .unwrap();
    assert_eq!(pending.phase, Phase::AwaitingApproval);
    assert!(task.transition(3, Action::Complete([1; 32])).await.is_err());
    assert!(task.transition(3, start()).await.is_err());
    let blocked = task.transition(3, Action::Approve([2; 32])).await.unwrap();
    assert_eq!(blocked.phase, Phase::Blocked);
    task.transition(4, Action::Verify(receipt(&first.attempt)))
        .await
        .unwrap();
    let approved = task.transition(5, Action::Approve([1; 32])).await.unwrap();
    assert_eq!(approved.phase, Phase::Verified);
    assert!(approved.approved_at.is_some());
    worker.shutdown().await.unwrap();
    let worker = TaskWorker::open(&path).await.unwrap();
    let task = worker.bind(KEY);
    let next = task.transition(6, Action::Complete([1; 32])).await.unwrap();
    assert_eq!(next.stage, "publish");
    assert_eq!(next.phase, Phase::Running);
    assert_ne!(next.attempt, first.attempt);
    assert!(next.approved_at.is_none() && next.evidence.is_none());
    assert!(task.transition(6, Action::Complete([1; 32])).await.is_err());
    task.transition(7, Action::EndTurn).await.unwrap();
    let proof = Evidence {
        stage: "publish".into(),
        ..receipt(&next.attempt)
    };
    task.transition(8, Action::Verify(proof)).await.unwrap();
    assert_eq!(
        task.transition(9, Action::Complete([1; 32]))
            .await
            .unwrap()
            .phase,
        Phase::Complete
    );
    worker.shutdown().await.unwrap();
}

#[tokio::test]
async fn end_turn_never_proves_completion_and_recovery_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let worker = TaskWorker::open(&path).await.unwrap();
    let task = worker.bind(KEY);
    task.record("pin", "t1", 0, Checkpoint::default())
        .await
        .unwrap();
    let started = task.transition(0, start()).await.unwrap();
    assert_eq!(started.phase, Phase::Running);
    let evidence = || receipt(&started.attempt);
    assert!(matches!(
        task.transition(0, start()).await,
        Err(StoreError::Conflict)
    ));
    assert_eq!(
        task.transition(1, Action::EndTurn).await.unwrap().phase,
        Phase::AwaitingEvidence
    );
    assert!(task.transition(2, Action::Complete([1; 32])).await.is_err());
    let bad = Evidence {
        artifact: [2; 32],
        ..evidence()
    };
    assert_eq!(
        task.transition(2, Action::Verify(bad)).await.unwrap().phase,
        Phase::Blocked
    );
    worker.shutdown().await.unwrap();
    let worker = TaskWorker::open(&path).await.unwrap();
    let task = worker.bind(KEY);
    assert_eq!(
        task.workflow().await.unwrap().unwrap().phase,
        Phase::Blocked
    );
    assert!(
        worker
            .bind(TaskKey {
                owner: "bob",
                ..KEY
            })
            .workflow()
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        task.transition(3, Action::Verify(evidence()))
            .await
            .unwrap()
            .phase,
        Phase::Verified
    );
    assert_eq!(
        task.transition(4, Action::Complete([2; 32]))
            .await
            .unwrap()
            .phase,
        Phase::Blocked
    );
    task.transition(5, Action::Verify(evidence()))
        .await
        .unwrap();
    assert_eq!(
        task.transition(6, Action::Complete([1; 32]))
            .await
            .unwrap()
            .phase,
        Phase::Complete
    );
    assert!(task.transition(7, Action::Complete([1; 32])).await.is_err());
    let previous = task.workflow().await.unwrap().unwrap().evidence.unwrap();
    task.transition(7, start()).await.unwrap();
    task.transition(8, Action::EndTurn).await.unwrap();
    let replay = task.transition(9, Action::Verify(previous)).await.unwrap();
    assert_eq!(
        replay.phase,
        Phase::Blocked,
        "old pass reused on a new attempt"
    );
    assert!(replay.reason.unwrap().contains("attempt"));
    worker.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_receipts_and_later_task_edits_block_progress() {
    let dir = tempfile::tempdir().unwrap();
    let worker = TaskWorker::open(&dir.path().join("state.db"))
        .await
        .unwrap();
    let task = worker.bind(KEY);
    task.record("pin", "t1", 0, Checkpoint::default())
        .await
        .unwrap();
    let started = task.transition(0, start()).await.unwrap();
    let evidence = || receipt(&started.attempt);
    let mut state = task.transition(1, Action::EndTurn).await.unwrap();
    for invalid in [
        Evidence {
            expires_at: 0,
            ..evidence()
        },
        Evidence {
            verifier: "other".into(),
            ..evidence()
        },
        Evidence {
            stage: "other".into(),
            ..evidence()
        },
        Evidence {
            verdict: Verdict::Unknown,
            ..evidence()
        },
        Evidence {
            task_revision: 2,
            ..evidence()
        },
    ] {
        state = task
            .transition(state.sequence, Action::Verify(invalid))
            .await
            .unwrap();
        assert_eq!(state.phase, Phase::Blocked);
        assert!(state.reason.is_some());
    }
    state = task
        .transition(state.sequence, Action::Verify(evidence()))
        .await
        .unwrap();
    task.record("correct", "t2", 1, Checkpoint::default())
        .await
        .unwrap();
    state = task
        .transition(state.sequence, Action::Complete([1; 32]))
        .await
        .unwrap();
    assert_eq!(state.phase, Phase::Blocked);
    assert_eq!(
        task.transition(state.sequence, Action::Cancel)
            .await
            .unwrap()
            .phase,
        Phase::Cancelled
    );
    worker.shutdown().await.unwrap();
}
