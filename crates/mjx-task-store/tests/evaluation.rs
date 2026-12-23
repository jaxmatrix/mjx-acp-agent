use mjx_skills::Catalog;
use mjx_task_store::{
    Checkpoint, TaskKey, TaskWorker,
    learning::{LearningMode, evaluation::Case},
    workflow::Verdict::*,
};

#[tokio::test]
async fn matched_cases_require_improvement_and_preserved_controls() {
    let dir = tempfile::tempdir().unwrap();
    let worker = TaskWorker::open(&dir.path().join("tasks.sqlite"))
        .await
        .unwrap();
    let key = TaskKey {
        owner: "alice",
        project: "reports",
        bot: "reviewer",
        task: "audit",
    };
    let task = worker.bind(key);
    task.record("first", "t1", 0, Checkpoint::default())
        .await
        .unwrap();
    let correction = Checkpoint {
        constraints: vec!["Verify totals".into()],
        ..Checkpoint::default()
    };
    task.record_edit("fix", "t2", 1, correction, true)
        .await
        .unwrap();
    let mode = LearningMode::Suggest;
    let id = task.retain_proposal(mode, 2, 0).await.unwrap();
    let base = "---\nname: review\ndescription: Review report\n---\nKeep original";
    let mut catalog = Catalog::default();
    catalog.add("review", base).unwrap();
    let pin = &catalog.resolve(&["review"]).unwrap()[0];
    let target = Case {
        id: "totals",
        target: true,
    };
    let control = Case {
        id: "original",
        target: false,
    };
    let cases = [target, control];
    let candidate = task.prepare_lesson(mode, &id, pin, base).await.unwrap();
    let mut calls = Vec::new();
    let report = candidate
        .evaluate(&cases, |case, doc| {
            calls.push((case.id, doc.to_owned()));
            let rule = if case.target {
                "Verify totals"
            } else {
                "Keep original"
            };
            if doc.lines().any(|line| line == rule) {
                Pass
            } else {
                Fail
            }
        })
        .unwrap();
    assert!(report.eligible());
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0], ("totals", base.to_string()));
    assert_eq!(calls[1], ("totals", format!("{base}\n\nVerify totals\n")));
    assert_eq!(calls[2], ("original", calls[0].1.clone()));
    assert_eq!(calls[3], ("original", calls[1].1.clone()));
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["base_digest"], pin.digest);
    assert_ne!(json["candidate_digest"], pin.digest);
    assert_eq!(json["proposal"], id);
    assert!(!json.to_string().contains("Verify totals"));
    assert!(!candidate.evaluate(&cases, |_, _| Pass).unwrap().eligible());
    assert!(
        !candidate
            .evaluate(&cases, |_, _| Unknown)
            .unwrap()
            .eligible()
    );
    assert!(
        !candidate
            .evaluate(&cases, |case, doc| if case.target == (doc == base) {
                Fail
            } else {
                Pass
            })
            .unwrap()
            .eligible()
    );
    for invalid in [&[target][..], &[target, target, control], &[control]] {
        assert!(
            candidate
                .evaluate(invalid, |_, _| panic!("invalid suite ran"))
                .is_err()
        );
    }
    assert!(
        task.prepare_lesson(mode, &id, pin, &format!("{base} changed"))
            .await
            .is_err()
    );
    assert!(
        task.prepare_lesson(LearningMode::Observe, &id, pin, base)
            .await
            .is_err()
    );
    assert!(
        worker
            .bind(TaskKey {
                task: "other",
                ..key
            })
            .prepare_lesson(mode, &id, pin, base)
            .await
            .is_err()
    );
    let lock = catalog.resolve(&["review"]).unwrap();
    let suite = "a".repeat(64);
    let reviewed = report.review_digest(&suite, &lock).unwrap();
    let failed = candidate.evaluate(&cases, |_, _| Unknown).unwrap();
    assert!(
        task.approve_lesson(
            mode,
            &failed,
            &suite,
            &lock,
            &failed.review_digest(&suite, &lock).unwrap()
        )
        .await
        .is_err()
    );
    assert!(
        task.approve_lesson(mode, &report, &"b".repeat(64), &lock, &reviewed)
            .await
            .is_err()
    );
    assert!(
        task.approve_lesson(LearningMode::Observe, &report, &suite, &lock, &reviewed)
            .await
            .is_err()
    );
    assert!(
        worker
            .bind(TaskKey {
                owner: "other",
                ..key
            })
            .approve_lesson(mode, &report, &suite, &lock, &reviewed)
            .await
            .is_err()
    );
    let activate = || task.activate_lesson(mode, &report, &suite, &lock, &reviewed, 0);
    assert!(activate().await.is_err());
    task.approve_lesson(mode, &report, &suite, &lock, &reviewed)
        .await
        .unwrap();
    assert_eq!(activate().await.unwrap(), 1);
    assert!(activate().await.is_err());
    worker.shutdown().await.unwrap();
    let worker = TaskWorker::open(&dir.path().join("tasks.sqlite"))
        .await
        .unwrap();
    let task = worker.bind(key);
    assert!(task.lesson_approved(&id, &reviewed).await.unwrap());
    let first = task.lesson_revision("review", None).await.unwrap().unwrap();
    assert_eq!(first.version, 1);
    assert_eq!(first.digest, json["candidate_digest"]);
    assert_eq!(first.addition.as_deref(), Some("Verify totals"));
    assert!(
        worker
            .bind(TaskKey {
                task: "other",
                ..key
            })
            .lesson_revision("review", None)
            .await
            .unwrap()
            .is_none()
    );
    assert!(task.rollback_lesson("review", 0).await.is_err());
    assert_eq!(task.rollback_lesson("review", 1).await.unwrap(), 2);
    let restored = task.lesson_revision("review", None).await.unwrap().unwrap();
    assert_eq!(restored.digest, pin.digest);
    assert_eq!(restored.addition, None);
    assert_eq!(
        task.lesson_revision("review", Some(1))
            .await
            .unwrap()
            .unwrap(),
        first
    );
    assert!(task.rollback_lesson("review", 2).await.is_err());
    assert!(!task.lesson_approved(&id, &"b".repeat(64)).await.unwrap());
    task.approve_lesson(mode, &report, &suite, &lock, &reviewed)
        .await
        .unwrap();
    task.reject_proposal(mode, &id).await.unwrap();
    assert!(!task.lesson_approved(&id, &reviewed).await.unwrap());
    assert!(
        task.approve_lesson(mode, &report, &suite, &lock, &reviewed)
            .await
            .is_err()
    );
    assert!(task.prepare_lesson(mode, &id, pin, base).await.is_err());
    assert!(task.bot(None).await.unwrap().is_none());
    worker.shutdown().await.unwrap();
}
