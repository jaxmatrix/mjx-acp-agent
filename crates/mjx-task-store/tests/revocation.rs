use mjx_task_store::{TaskKey, TaskWorker};

const KEY: TaskKey<'static> = TaskKey {
    owner: "alice",
    project: "reports",
    bot: "reviewer",
    task: "audit",
};
const URI: &str = "viking://resources/reports/one";

#[tokio::test]
async fn forgotten_sources_stay_hidden_across_restarts_and_project_bots() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tasks.sqlite");
    let worker = TaskWorker::open(&path).await.unwrap();
    let task = worker.bind(KEY);
    for _ in 0..2 {
        task.forget_source(URI).await.unwrap();
    }
    worker.shutdown().await.unwrap();
    let worker = TaskWorker::open(&path).await.unwrap();
    let other_task = worker.bind(TaskKey {
        task: "other",
        bot: "writer",
        ..KEY
    });
    let sources = vec![
        URI.to_owned(),
        format!("{URI}/detail"),
        format!("{URI}-other"),
        "viking://resources/reports".into(),
        "viking://resources/reports/.overview.md".into(),
        "viking://resources/reports/.abstract.md".into(),
    ];
    assert_eq!(
        other_task.visible_sources(sources.clone()).await.unwrap(),
        vec![format!("{URI}-other")]
    );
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
        assert_eq!(
            worker
                .bind(other)
                .visible_sources(sources.clone())
                .await
                .unwrap(),
            sources
        );
    }
    worker.shutdown().await.unwrap();
}
