//! Exercise the actual loopback server with a private, disposable task store.
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

async fn start(base: &std::path::Path, task: &str) -> (Child, String) {
    start_with_recall(base, task, None).await
}

async fn start_with_recall(
    base: &std::path::Path,
    task: &str,
    provider: Option<std::net::SocketAddr>,
) -> (Child, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mjx-acp-server"));
    if base.join("workflow.json").exists() {
        command
            .arg("--workflow-plan")
            .arg(std::fs::read_to_string(base.join("workflow.json")).unwrap());
    }
    if base.join("enable-verifier").exists() {
        command.args([
            "--verify-artifact",
            "report.txt",
            "--expected-sha256",
            "2687f86ed6784b8a5fca36e6c468e12aa44dc3c7e8137e3160d1a95079bdcd02",
        ]);
    }
    if let Ok(mode) = std::fs::read_to_string(base.join("learning-mode")) {
        command.args(["--learning", &mode]);
    }
    if let Ok(checks) = std::fs::read_to_string(base.join("lesson-checks.json")) {
        command.args(["--lesson-checks", &checks]);
    }
    if base.join("skills").exists() {
        command.args(["--skills-dir", "skills"]);
    }
    if let Some(address) = provider {
        command
            .args([
                "--openviking",
                &address.to_string(),
                "--recall-root",
                "viking://resources/reports",
            ])
            .stdin(Stdio::piped());
    }
    let mut child = command
        .current_dir(base)
        .args([
            "--bind",
            "127.0.0.1:0",
            "--task-store-dir",
            "private",
            "--task-scope",
            "alice",
            "reviewer",
            task,
        ])
        .env("MJX_LOG", "info")
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let ready = tokio::time::timeout(Duration::from_secs(15), async {
        if let Some(mut input) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            input.write_all(b"fixture-only\n").await?;
        }
        while let Some(line) = lines.next_line().await? {
            if let Some((_, address)) = line.split_once("listening on http://127.0.0.1:") {
                let port: String = address.chars().take_while(char::is_ascii_digit).collect();
                return Ok(format!("http://127.0.0.1:{port}"));
            }
        }
        Err(std::io::Error::other("server exited before listening"))
    })
    .await;
    let Ok(Ok(origin)) = ready else {
        let _ = child.kill().await;
        panic!("server startup failed: {ready:?}");
    };
    // Keep consuming logs so a full pipe cannot stall requests or shutdown.
    tokio::spawn(async move {
        let _ = tokio::io::copy(&mut lines.into_inner(), &mut tokio::io::sink()).await;
    });
    (child, origin)
}

async fn stop(mut child: Child) {
    #[cfg(unix)]
    {
        let stopped = tokio::time::timeout(Duration::from_secs(5), async {
            let status = Command::new("kill")
                .args(["-TERM", &child.id().unwrap().to_string()])
                .kill_on_drop(true)
                .status()
                .await?;
            if !status.success() {
                return Err(std::io::Error::other("could not signal server"));
            }
            child.wait().await
        })
        .await;
        let Ok(Ok(status)) = stopped else {
            let _ = child.kill().await;
            panic!("server shutdown failed: {stopped:?}");
        };
        assert!(status.success(), "server exited with {status}");
    }
    #[cfg(not(unix))]
    child.kill().await.unwrap();
}

#[tokio::test]
async fn ordered_workflow_requires_approval_and_pins_the_whole_policy() {
    use serde_json::{Value, json};
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    for name in ["workspace", "private"] {
        std::fs::create_dir(base.join(name)).unwrap();
    }
    std::fs::write(
        base.join("mjx.toml"),
        "[workspace]\nroots=['workspace']\n[registry]\nurl='http://127.0.0.1:1/offline'\n",
    )
    .unwrap();
    let digest = "2687f86ed6784b8a5fca36e6c468e12aa44dc3c7e8137e3160d1a95079bdcd02";
    let mut policy = json!([{"file":"first.txt","sha256":digest,"approval":true},{"file":"second.txt","sha256":digest}]);
    let plan = base.join("workflow.json");
    std::fs::write(&plan, policy.to_string()).unwrap();
    let first = base.join("workspace/first.txt");
    std::fs::write(&first, "approved").unwrap();
    std::fs::write(base.join("workspace/second.txt"), "approved").unwrap();
    let client = reqwest::Client::new();
    let post = |origin: &str, body: Value| {
        client
            .post(format!("{origin}/api/task/workflow"))
            .header("origin", origin)
            .json(&body)
            .send()
    };
    let (server, origin) = start(base, "audit").await;
    let data = post(&origin, json!({"action":"load"}))
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(data["count"], 2);
    let binding = &data["binding"];
    client.post(format!("{origin}/api/task/checkpoint")).header("origin",&origin).json(&json!({
        "action":"save","binding":binding,"expected":0,"turn":"t1","event":"e1",
        "state":{"objective":"review","constraints":[],"next_step":"verify","outstanding_checks":[],"unresolved_effects":[]}
    })).send().await.unwrap().error_for_status().unwrap();
    for expected in 0..2 {
        client.post(format!("{origin}/api/task/bot")).header("origin", &origin).json(&json!({
            "action":"save","binding":binding,"expected":expected,
            "definition":{"name":"Review","mode":"append","instructions":format!("private-{expected}")}
        })).send().await.unwrap().error_for_status().unwrap();
    }
    let attribution = json!({"agent":"mock","bot":"reviewer","revision":1});
    for invalid in [
        json!({"agent":"mock","bot":"other","revision":1}),
        json!({"agent":"mock","bot":"reviewer","revision":3}),
        json!({"agent":"mock","bot":"reviewer","revision":1,"lesson":{"skill":"review","version":1,"digest":"a".repeat(64)}}),
    ] {
        assert_eq!(
            post(
                &origin,
                json!({"action":"start","binding":binding,"expected":0,"attribution":invalid})
            )
            .await
            .unwrap()
            .status(),
            409
        );
    }
    for invalid in ["".to_owned(), "private text".to_owned(), "a".repeat(65)] {
        let body = json!({"action":"start","binding":binding,"expected":0,"task_class":invalid});
        assert_eq!(post(&origin, body).await.unwrap().status(), 422);
    }
    let step = |action: &str, expected: i64| {
        let mut body = json!({"action":action,"binding":binding,"expected":expected});
        if action == "start" {
            body["task_class"] = "audit.v1".into();
            body["attribution"] = attribution.clone();
        }
        post(&origin, body)
    };
    for (seq, command, phase) in [
        (0, "start", "running"),
        (1, "submit", "awaiting_evidence"),
        (2, "verify", "awaiting_approval"),
        (3, "approve", "blocked"),
        (4, "verify", "awaiting_approval"),
        (5, "approve", "verified"),
        (6, "complete", "running"),
    ] {
        if seq == 3 {
            assert_eq!(step("complete", seq).await.unwrap().status(), 409);
            std::fs::write(&first, "changed").unwrap();
        }
        if seq == 4 {
            std::fs::write(&first, "approved").unwrap();
        }
        let result = step(command, seq)
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(result["attribution"], attribution);
        assert_eq!(result["task_class"], "audit.v1");
        if seq == 0 {
            assert_eq!(
                post(
                    &origin,
                    json!({"action":"submit","binding":binding,"expected":1,"task_class":"new"})
                )
                .await
                .unwrap()
                .status(),
                400
            );
        }
        assert!(!result.to_string().contains("private-"));
        assert_eq!(result["phase"], phase);
        if seq == 6 {
            assert_eq!(result["position"], 2);
            assert_eq!(result["artifact"], "second.txt");
            assert!(result["approved_at"].is_null());
        }
    }
    stop(server).await;
    policy[0]["approval"] = false.into();
    std::fs::write(plan, policy.to_string()).unwrap();
    let (server, origin) = start(base, "audit").await;
    let blocked = post(&origin, json!({"action":"load"}))
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(blocked["attribution"], attribution);
    assert_eq!(blocked["phase"], "blocked");
    assert_eq!(
        post(
            &origin,
            json!({"action":"submit","expected":7,"binding":blocked["binding"]})
        )
        .await
        .unwrap()
        .status(),
        409
    );
    stop(server).await;
}

#[tokio::test]
async fn workflow_verifies_only_operator_selected_bytes_and_rechecks_before_completion() {
    use serde_json::{Value, json};
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    for name in ["workspace", "private"] {
        std::fs::create_dir(base.join(name)).unwrap();
    }
    std::fs::write(
        base.join("mjx.toml"),
        "[workspace]\nroots=['workspace']\n[registry]\nurl='http://127.0.0.1:1/offline'\n",
    )
    .unwrap();
    std::fs::write(base.join("enable-verifier"), "").unwrap();
    let (server, origin) = start(base, "audit").await;
    let client = reqwest::Client::new();
    let url = format!("{origin}/api/task/workflow");
    let post = |body: Value| {
        client
            .post(&url)
            .header("origin", &origin)
            .json(&body)
            .send()
    };
    let initial = post(json!({"action":"load"}))
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let binding = &initial["binding"];
    assert_eq!(initial["phase"], "ready");
    let step = |action: &str, expected: i64| {
        post(json!({"action":action,"binding":binding,"expected":expected}))
    };
    assert_eq!(step("start", 0).await.unwrap().status(), 409);
    client.post(format!("{origin}/api/task/checkpoint")).header("origin",&origin).json(&json!({
        "action":"save","binding":binding,"expected":0,"turn":"t1","event":"e1",
        "state":{"objective":"review","constraints":[],"next_step":"verify","outstanding_checks":[],"unresolved_effects":[]}
    })).send().await.unwrap().error_for_status().unwrap();
    assert_eq!(
        post(json!({"action":"start","binding":"old","expected":0}))
            .await
            .unwrap()
            .status(),
        412
    );
    assert_eq!(
        post(json!({"action":"verify","binding":binding,"expected":0,"verdict":"pass"}))
            .await
            .unwrap()
            .status(),
        422
    );
    let file = base.join("workspace/report.txt");
    for (seq, action, phase) in [
        (0, "start", "running"),
        (1, "submit", "awaiting_evidence"),
        (2, "verify", "blocked"),
        (3, "verify", "verified"),
        (4, "complete", "blocked"),
        (5, "verify", "verified"),
        (6, "complete", "complete"),
    ] {
        if seq == 3 || seq == 5 {
            std::fs::write(&file, "approved").unwrap();
        }
        if seq == 4 {
            std::fs::write(&file, "edited").unwrap();
        }
        let result = step(action, seq)
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(result["phase"], phase);
        assert_eq!(result["sequence"], seq + 1);
        if phase == "blocked" {
            assert!(result["reason"].is_string());
        }
        if seq == 1 {
            assert_eq!(step("complete", 2).await.unwrap().status(), 409);
        }
    }
    stop(server).await;
}

#[tokio::test]
async fn skills_require_explicit_root_and_revalidate_transitive_locks() {
    use serde_json::{Value, json};
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    for name in ["workspace", "private"] {
        std::fs::create_dir(base.join(name)).unwrap();
    }
    std::fs::write(
        base.join("mjx.toml"),
        "[workspace]\nroots=['workspace']\n[registry]\nurl='http://127.0.0.1:1/offline'\n",
    )
    .unwrap();
    let client = reqwest::Client::new();
    let (server, origin) = start(base, "audit").await;
    let index = json!({"action":"index"});
    assert_eq!(
        client
            .post(format!("{origin}/api/task/skills"))
            .header("origin", &origin)
            .json(&index)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    stop(server).await;
    for (name, deps) in [("review", "verify"), ("verify", ""), ("unused", "")] {
        let package = base.join("skills").join(name);
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("SKILL.md"), format!("---\nname: {name}\ndescription: Fixture\nmetadata:\n  mjx-requires: '{deps}'\n---\nprivate {name}")).unwrap();
    }
    let (server, origin) = start(base, "audit").await;
    let url = format!("{origin}/api/task/skills");
    let post = |body: Value| {
        client
            .post(&url)
            .header("origin", &origin)
            .json(&body)
            .send()
    };
    assert_eq!(
        client
            .post(&url)
            .json(&index)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let response = post(index).await.unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    let data = response.json::<Value>().await.unwrap();
    assert_eq!(data["skills"].as_array().unwrap().len(), 3);
    assert!(!data.to_string().contains("private"));
    let binding = &data["binding"];
    assert_eq!(
        post(json!({"action":"resolve","binding":"old","requested":["review"]}))
            .await
            .unwrap()
            .status(),
        412
    );
    assert_eq!(
        post(json!({"action":"resolve","binding":binding,"requested":["missing"]}))
            .await
            .unwrap()
            .status(),
        422
    );
    let result = post(json!({"action":"resolve","binding":binding,"requested":["review"]}))
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(result["pins"][0]["name"], "verify");
    assert!(!result.to_string().contains("private"));
    let load =
        json!({"action":"load","binding":binding,"requested":["review"],"pins":result["pins"]});
    let checked = post(load.clone())
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(
        checked["instructions"],
        json!(["private verify", "private review"])
    );
    let mut forged = load.clone();
    forged["pins"][0]["name"] = "../outside".into();
    assert_eq!(post(forged).await.unwrap().status(), 409);
    let bot = |body: Value| {
        client
            .post(format!("{origin}/api/task/bot"))
            .header("origin", &origin)
            .json(&body)
            .send()
    };
    let skills = json!({"requested":["review"],"pins":result["pins"]});
    let mut save = json!({"action":"save","expected":0,"binding":binding,"definition":{"name":"Reviewer","mode":"append","instructions":"Check totals","skills":skills}});
    let mut tampered = save.clone();
    tampered["definition"]["skills"]["pins"][0]["digest"] = "invalid".into();
    assert_eq!(bot(tampered).await.unwrap().status(), 409);
    let saved = bot(save.clone())
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(saved["bot"]["definition"]["skills"], skills);
    assert!(!saved.to_string().contains("private verify"));
    let copy = bot(json!({"action":"clone","expected":1,"binding":binding,"name":"Copy"}))
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(copy["bot"]["definition"]["skills"], skills);
    let package = |body: Value| {
        client
            .post(format!("{origin}/api/task/package"))
            .header("origin", &origin)
            .json(&body)
            .send()
    };
    let export = json!({"action":"preview_export", "binding":binding,"revision":1});
    assert_eq!(
        package(json!({"action":"preview_export","binding":"expired","revision":1}))
            .await
            .unwrap()
            .status(),
        412
    );
    let preview = package(export.clone())
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(preview["definition"], saved["bot"]["definition"]);
    assert_eq!(preview["documents"].as_array().unwrap().len(), 2);
    assert!(
        preview["documents"][0]
            .as_str()
            .unwrap()
            .contains("private verify")
    );
    assert!(!preview.to_string().contains("private unused"));
    assert_eq!(preview["grants"], json!([]));
    let confirm = json!({"action":"export","binding":binding,"revision":1,"ticket":preview["ticket"],"digest":preview["digest"]});
    let response = package(confirm.clone())
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    let data = response.json::<Value>().await.unwrap()["package"].clone();
    assert_eq!(package(confirm).await.unwrap().status(), 409);
    let inspect = json!({"action":"preview_import","binding":binding,"package":data});
    let review = package(inspect.clone())
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(review["compatible"], true);
    let install = json!({"action":"install","binding":binding,"ticket":review["ticket"],"digest":review["digest"],"package":data});
    let mut wrong = install.clone();
    wrong["digest"] = "wrong".into();
    assert_eq!(package(wrong).await.unwrap().status(), 409);
    let installed = package(install.clone())
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_ne!(installed["id"].as_str().unwrap(), "reviewer");
    assert_eq!(package(install.clone()).await.unwrap().status(), 409);
    let next = package(inspect)
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let mut stale = install;
    stale["ticket"] = next["ticket"].clone();
    std::fs::write(base.join("skills/verify/SKILL.md"), "changed").unwrap();
    assert_eq!(package(stale).await.unwrap().status(), 409);
    assert_eq!(package(export).await.unwrap().status(), 409);
    assert_eq!(post(load).await.unwrap().status(), 409);
    save["expected"] = 1.into();
    assert_eq!(bot(save).await.unwrap().status(), 409);
    let original = bot(json!({"action":"load"}))
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(original, saved);
    stop(server).await;
}

#[tokio::test]
async fn retirement_requires_confirmation_and_closes_live_task_routes() {
    use axum::{Json, Router, routing::post};
    use serde_json::{Value, json};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    for name in ["workspace", "private"] {
        std::fs::create_dir(base.join(name)).unwrap();
    }
    std::fs::write(
        base.join("mjx.toml"),
        "[workspace]\nroots=['workspace']\n[registry]\nurl='http://127.0.0.1:1/offline'\n",
    )
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let fixture = Router::new().route(
        "/api/v1/search/search",
        post(move || {
            seen.fetch_add(1, Ordering::SeqCst);
            async { Json(json!({"status":"ok","result":{"resources":[]}})) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let provider = tokio::spawn(async move { axum::serve(listener, fixture).await.unwrap() });
    let (server, origin) = start_with_recall(base, "audit", Some(address)).await;
    let client = reqwest::Client::new();
    let send = |route: &str, body: Value| {
        client
            .post(format!("{origin}/api/task/{route}"))
            .header("origin", &origin)
            .json(&body)
            .send()
    };
    let load = || send("checkpoint", json!({"action":"load"}));
    let binding = load().await.unwrap().json::<Value>().await.unwrap()["binding"].clone();
    let save = json!({"action":"save","binding":binding,"expected":0,"event":"e1","turn":"t1",
        "state":{"objective":"private-canary","constraints":[],"next_step":"review","outstanding_checks":[],"unresolved_effects":[]}});
    send("checkpoint", save.clone())
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let retire = |revision: &str, confirm: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mjx-acp-server"));
        cmd.current_dir(base).kill_on_drop(true).args([
            "--task-store-dir",
            "private",
            "--task-scope",
            "alice",
            "reviewer",
            "audit",
            "--retire-task",
            revision,
            confirm,
        ]);
        async move {
            tokio::time::timeout(Duration::from_secs(20), cmd.output())
                .await
                .unwrap()
                .unwrap()
        }
    };
    let prune = |days: &str, confirm: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mjx-acp-server"));
        cmd.current_dir(base).kill_on_drop(true).args([
            "--task-store-dir",
            "private",
            "--task-scope",
            "alice",
            "reviewer",
            "audit",
            "--prune-task-history",
            "keep",
            days,
            confirm,
        ]);
        async move {
            tokio::time::timeout(Duration::from_secs(20), cmd.output())
                .await
                .unwrap()
                .unwrap()
        }
    };
    assert!(!prune("30", "other").await.status.success());
    assert!(!prune("0", "audit").await.status.success());
    assert!(!prune("keep", "audit").await.status.success());
    let pruned = prune("30", "audit").await;
    assert!(
        pruned.status.success(),
        "{}",
        String::from_utf8_lossy(&pruned.stderr)
    );
    assert!(
        String::from_utf8_lossy(&pruned.stdout)
            .contains("0 lesson versions, 0 handoff destinations")
    );
    assert!(!retire("1", "other").await.status.success());
    assert!(!retire("2", "audit").await.status.success());
    assert_eq!(
        load().await.unwrap().json::<Value>().await.unwrap()["revision"],
        1
    );
    let result = retire("1", "audit").await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!String::from_utf8_lossy(&result.stdout).contains("private-canary"));
    assert_eq!(load().await.unwrap().status(), 410);
    assert_eq!(send("checkpoint", save).await.unwrap().status(), 410);
    assert_eq!(
        send(
            "recall",
            json!({"binding":binding,"query":"must not leave"})
        )
        .await
        .unwrap()
        .status(),
        410
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    stop(server).await;
    provider.abort();
    let _ = provider.await;
    let (server, origin) = start(base, "audit").await;
    assert_eq!(
        client
            .post(format!("{origin}/api/task/checkpoint"))
            .header("origin", &origin)
            .json(&json!({"action":"load"}))
            .send()
            .await
            .unwrap()
            .status(),
        410
    );
    stop(server).await;
}

#[tokio::test]
async fn recall_in_flight_cannot_return_content_after_retirement() {
    use axum::{Json, Router, routing::post};
    use serde_json::{Value, json};
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    for name in ["workspace", "private"] {
        std::fs::create_dir(base.join(name)).unwrap();
    }
    std::fs::write(
        base.join("mjx.toml"),
        "[workspace]\nroots=['workspace']\n[registry]\nurl='http://127.0.0.1:1/offline'\n",
    )
    .unwrap();
    let worker = mjx_task_store::TaskWorker::open(&base.join("private/tasks.sqlite"))
        .await
        .unwrap();
    let project = base.join("workspace").canonicalize().unwrap();
    let task = worker.bind(mjx_task_store::TaskKey {
        owner: "alice",
        bot: "reviewer",
        project: project.to_str().unwrap(),
        task: "audit",
    });
    task.record("e1", "t1", 0, Default::default())
        .await
        .unwrap();
    // Retire through a second DB connection after the provider sees the request,
    // before it releases a result that would ordinarily be in scope.
    let retiring = task.clone();
    let fixture = Router::new().route("/api/v1/search/search",post(move || {
        let task = retiring.clone();
        async move {
            task.retire_task(1).await.unwrap();
            Json(json!({"status":"ok","result":{"resources":[{"context_type":"resource","uri":"viking://resources/reports/old","abstract":"late-canary","score":0.9}]}}))
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let provider = tokio::spawn(async move { axum::serve(listener, fixture).await.unwrap() });
    let (server, origin) = start_with_recall(base, "audit", Some(address)).await;
    let client = reqwest::Client::new();
    let send = |route: &str, body: Value| {
        client
            .post(format!("{origin}/api/task/{route}"))
            .header("origin", &origin)
            .json(&body)
            .send()
    };
    let initial = send("checkpoint", json!({"action":"load"}))
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let result = send(
        "recall",
        json!({"binding":initial["binding"],"query":"review"}),
    )
    .await
    .unwrap();
    assert!(task.is_retired().await.unwrap());
    assert_eq!(result.status(), 410);
    assert!(!result.text().await.unwrap().contains("late-canary"));
    assert_eq!(task.recall_counts().await.unwrap(), (0, 0));
    stop(server).await;
    provider.abort();
    let _ = provider.await;
    worker.shutdown().await.unwrap();
}

#[tokio::test]
async fn recall_enforces_operator_root_and_current_binding() {
    use axum::{Json, Router, http::HeaderMap, routing::post};
    use serde_json::{Value, json};
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    for name in ["workspace", "private"] {
        std::fs::create_dir(base.join(name)).unwrap();
    }
    std::fs::write(
        base.join("mjx.toml"),
        "[workspace]\nroots=['workspace']\n[registry]\nurl='http://127.0.0.1:1/offline'\n",
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fixture = Router::new().route("/api/v1/search/search", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
        assert_eq!(headers["x-api-key"], "fixture-only");
        assert_eq!(body["target_uri"], "viking://resources/reports");
        if body["query"] == "stall" { return std::future::pending().await; }
        if body["query"] == "offline" { return Json(json!({"status":"error"})); }
        assert_eq!(body["query"], "review");
        Json(json!({"status":"ok","result":{"resources":[
            {"context_type":"resource","uri":"viking://resources/reports/check","abstract":"verify totals","score":0.9},
            {"context_type":"resource","uri":"viking://resources/other","abstract":"private"}
        ]}}))
    }));
    let provider = tokio::spawn(async move { axum::serve(listener, fixture).await.unwrap() });
    let client = reqwest::Client::new();
    let (server, origin) = start_with_recall(base, "audit", Some(address)).await;
    let url = format!("{origin}/api/task/recall");
    let checkpoint = || {
        client
            .post(format!("{origin}/api/task/checkpoint"))
            .header("origin", &origin)
            .json(&json!({"action":"load"}))
            .send()
    };
    let binding = checkpoint().await.unwrap().json::<Value>().await.unwrap()["binding"].clone();
    let search = |body: Value| {
        client
            .post(&url)
            .header("origin", &origin)
            .json(&body)
            .send()
    };
    let query = json!({"binding":binding,"query":"review"});
    assert_eq!(
        client
            .post(&url)
            .json(&query)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        search(json!({"binding":"old","query":"review"}))
            .await
            .unwrap()
            .status(),
        412
    );
    assert_eq!(
        search(json!({"binding":binding,"query":"review","root":"other"}))
            .await
            .unwrap()
            .status(),
        422
    );
    let response = search(query.clone()).await.unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    let result = response.json::<Value>().await.unwrap();
    assert_eq!(
        result,
        json!({"binding":binding,"sources":[{"uri":"viking://resources/reports/check","excerpt":"verify totals","score":0.9}]})
    );
    assert_eq!(
        search(json!({"binding":binding,"query":"offline"}))
            .await
            .unwrap()
            .status(),
        503
    );
    let forget = |data: Value| {
        client
            .post(format!("{origin}/api/task/recall/forget"))
            .header("origin", &origin)
            .json(&data)
            .send()
    };
    let uri = "viking://resources/reports/check";
    assert_eq!(
        forget(json!({"binding":"old","uri":uri}))
            .await
            .unwrap()
            .status(),
        412
    );
    assert_eq!(
        forget(json!({"binding":binding,"uri":"viking://resources/reports-other"}))
            .await
            .unwrap()
            .status(),
        403
    );
    let removed = forget(json!({"binding":binding,"uri":uri}))
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(removed["remote_deleted"], false);
    assert_eq!(removed["hidden"], true);
    let filtered = search(query.clone())
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(filtered["sources"], json!([]));
    assert_eq!(
        search(json!({"binding":binding,"query":""}))
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        search(json!({"binding":binding,"query":"stall"}))
            .await
            .unwrap()
            .status(),
        503
    );
    provider.abort();
    let _ = provider.await;
    assert_eq!(checkpoint().await.unwrap().status(), 200);
    stop(server).await;
    let worker = mjx_task_store::TaskWorker::open(&base.join("private/tasks.sqlite"))
        .await
        .unwrap();
    let project = base.join("workspace").canonicalize().unwrap();
    let key = mjx_task_store::TaskKey {
        owner: "alice",
        bot: "reviewer",
        project: project.to_str().unwrap(),
        task: "audit",
    };
    assert_eq!(worker.bind(key).recall_counts().await.unwrap(), (2, 1));
    assert_eq!(
        worker
            .bind(mjx_task_store::TaskKey {
                task: "other",
                ..key
            })
            .recall_counts()
            .await
            .unwrap(),
        (0, 0)
    );
    worker.shutdown().await.unwrap();
    let (server, origin) = start(base, "audit").await;
    assert_eq!(
        client
            .post(format!("{origin}/api/task/recall"))
            .header("origin", &origin)
            .json(&query)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    stop(server).await;
}

#[tokio::test]
async fn bot_api_is_bound_to_the_operator_and_checks_revisions() {
    use serde_json::{Value, json};
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    for name in ["workspace", "private"] {
        std::fs::create_dir(base.join(name)).unwrap();
    }
    std::fs::write(
        base.join("mjx.toml"),
        "[workspace]\nroots=['workspace']\n[registry]\nurl='http://127.0.0.1:1/offline'\n",
    )
    .unwrap();
    let (server, origin) = start(base, "audit").await;
    let client = reqwest::Client::new();
    let url = format!("{origin}/api/task/bot");
    let post = |data: Value| {
        client
            .post(&url)
            .header("origin", &origin)
            .json(&data)
            .send()
    };
    let load = json!({"action":"load"});
    assert_eq!(
        client.post(&url).json(&load).send().await.unwrap().status(),
        403
    );
    assert_eq!(
        post(json!({"action":"load","bot":"other"}))
            .await
            .unwrap()
            .status(),
        422
    );
    let initial = post(load.clone())
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert!(initial["bot"].is_null());
    let binding = initial["binding"].as_str().unwrap();
    let mut save = json!({"action":"save","binding":binding,"expected":0,"definition":{"name":"Reviewer","mode":"override","instructions":""}});
    assert_eq!(post(save.clone()).await.unwrap().status(), 422);
    save["definition"]["instructions"] = "Verify totals".into();
    let saved = post(save.clone()).await.unwrap();
    assert_eq!(saved.headers()["cache-control"], "no-store");
    let created = saved.json::<Value>().await.unwrap();
    assert_eq!(created["bot"]["id"], "reviewer");
    assert_eq!(created["bot"]["revision"], 1);
    assert_eq!(post(save).await.unwrap().status(), 409);
    let copy = post(json!({"action":"clone","binding":binding,"expected":1,"name":"Copy"}))
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_ne!(copy["bot"]["id"].as_str().unwrap(), "reviewer");
    assert_eq!(
        post(json!({"action":"archive","expected":1,"binding":"expired","archived":true}))
            .await
            .unwrap()
            .status(),
        412
    );
    for (expected, archived) in [(1, true), (2, false)] {
        let result = post(
            json!({"action":"archive","expected":expected,"binding":binding,"archived":archived}),
        )
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
        assert_eq!(result["bot"]["archived"], archived);
    }
    let current = post(load).await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(current["bot"]["revision"], 3);
    assert_eq!(current["bot"]["definition"], created["bot"]["definition"]);
    let edited = post(json!({"action":"save","binding":binding,"expected":3,
        "definition":{"name":"Revised","mode":"append","instructions":"Inspect inputs"}}))
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap();
    assert_eq!(edited["bot"]["revision"], 4);
    let pinned = post(json!({"action":"load","revision":1}))
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(pinned, created);
    stop(server).await;
}

#[tokio::test]
async fn interrupted_handoff_requires_current_scope_and_explicit_reconciliation() {
    use serde_json::{Value, json};
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    for name in ["workspace", "private"] {
        std::fs::create_dir(base.join(name)).unwrap();
    }
    std::fs::write(
        base.join("mjx.toml"),
        "[workspace]\nroots=['workspace']\n[registry]\nurl='http://127.0.0.1:1/offline'\n",
    )
    .unwrap();
    let client = reqwest::Client::new();
    let post = |origin: &str, data: Value| {
        client
            .post(format!("{origin}/api/task/handoff"))
            .header("origin", origin)
            .json(&data)
            .send()
    };
    let (server, origin) = start(base, "audit").await;
    let load = json!({"action":"load"});
    assert_eq!(
        client
            .post(format!("{origin}/api/task/handoff"))
            .json(&load)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let response = post(&origin, load.clone()).await.unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    let first = response.json::<Value>().await.unwrap();
    assert!(first["receipt"].is_null());
    let binding = &first["binding"];
    let mut begin = json!({"action":"begin","binding":binding,"intent":{"revision":1,"id":"one","agent":"mock","session":"fresh","bytes":90}});
    assert_eq!(post(&origin, begin.clone()).await.unwrap().status(), 409);
    client.post(format!("{origin}/api/task/checkpoint")).header("origin",&origin).json(&json!({
        "action":"save","binding":binding,"expected":0,"turn":"t1","event":"e1",
        "state":{"objective":"private objective","constraints":[],"next_step":"","outstanding_checks":[],"unresolved_effects":[]}
    })).send().await.unwrap().error_for_status().unwrap();
    let mut invalid = begin.clone();
    invalid["intent"]["bytes"] = 16385.into();
    assert_eq!(post(&origin, invalid).await.unwrap().status(), 422);
    post(&origin, begin.clone())
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(post(&origin, begin.clone()).await.unwrap().status(), 409);
    stop(server).await;
    let (server, origin) = start(base, "audit").await;
    let result = post(&origin, load.clone())
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(result["receipt"]["outcome"], "uncertain");
    assert_eq!(result["receipt"]["intent"], begin["intent"]);
    assert!(!result.to_string().contains("private objective"));
    let mut resolve = json!({"action":"reconcile","binding":binding,"id":"one"});
    assert_eq!(post(&origin, resolve.clone()).await.unwrap().status(), 412);
    resolve["binding"] = result["binding"].clone();
    begin["binding"] = result["binding"].clone();
    begin["intent"]["id"] = "two".into();
    assert_eq!(post(&origin, begin.clone()).await.unwrap().status(), 409);
    post(&origin, resolve)
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    post(&origin, begin)
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let mut finish =
        json!({"action":"finish","binding":result["binding"],"id":"two","outcome":"reconciled"});
    assert_eq!(post(&origin, finish.clone()).await.unwrap().status(), 422);
    finish["outcome"] = "cancelled".into();
    post(&origin, finish)
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let last = post(&origin, load)
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(last["receipt"]["outcome"], "cancelled");
    stop(server).await;
}

#[tokio::test]
async fn learning_review_is_operator_scoped_and_read_only() {
    use serde_json::{Value, json};
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    for name in ["workspace", "private"] {
        std::fs::create_dir(base.join(name)).unwrap();
    }
    std::fs::write(
        base.join("mjx.toml"),
        "[workspace]\nroots=['workspace']\n[registry]\nurl='http://127.0.0.1:1/offline'\n",
    )
    .unwrap();
    let client = reqwest::Client::new();
    let dependency = base.join("skills/base/SKILL.md");
    for mode in ["off", "observe", "suggest"] {
        if mode == "suggest" {
            for (skill, deps) in [("base", ""), ("review", "base")] {
                let folder = base.join("skills").join(skill);
                std::fs::create_dir_all(&folder).unwrap();
                std::fs::write(folder.join("SKILL.md"), format!("---\nname: {skill}\ndescription: Test\nmetadata:\n  mjx-requires: '{deps}'\n---\nKeep original")).unwrap();
            }
            std::fs::write(base.join("lesson-checks.json"), json!({"skill":"review","cases":[
                {"id":"fix","target":true,"sha256":"e9f9e94e517c1a878edb72e7ba9fbf34d30d41c5f27fd2af86748edc47f7f93e"},
                {"id":"control","target":false,"sha256":"653666740fb0cd05de202385be4d615e59fc1804fb39089ba635ee676b14856e"}
            ]}).to_string()).unwrap();
        }
        if mode != "off" {
            std::fs::write(base.join("learning-mode"), mode).unwrap();
        }
        let (server, origin) = start(base, "audit").await;
        let post = |route: &str, body: Value| {
            client
                .post(format!("{origin}/api/task/{route}"))
                .header("origin", &origin)
                .json(&body)
                .send()
        };
        let load = || post("checkpoint", json!({"action":"load"}));
        let current = load().await.unwrap().json::<Value>().await.unwrap();
        let binding = &current["binding"];
        let review = json!({"binding":binding,"expected":2,"constraint":0});
        let signals = "learning/recurring";
        let response = post(signals, json!({"binding":binding,"expected":2}))
            .await
            .unwrap();
        if mode == "off" {
            assert_eq!(response.status(), 404);
        } else {
            assert_eq!(response.status(), 200);
            assert_eq!(response.headers()["cache-control"], "no-store");
            assert_eq!(
                response.json::<Value>().await.unwrap(),
                json!({"binding":binding,"revision":2,"signals":[]})
            );
            assert_eq!(
                post(signals, json!({"binding":"old","expected":2}))
                    .await
                    .unwrap()
                    .status(),
                412
            );
            assert_eq!(
                post(signals, json!({"binding":binding,"expected":1}))
                    .await
                    .unwrap()
                    .status(),
                409
            );
            assert_eq!(
                post(
                    signals,
                    json!({"binding":binding,"expected":2,"mode":"suggest"})
                )
                .await
                .unwrap()
                .status(),
                422
            );
        }
        if mode == "off" {
            for expected in 0..2 {
                post("checkpoint",json!({"action":"save","binding":binding,"expected":expected,"correction":expected==1,
                    "event":format!("e{expected}"),"turn":"manual","state":{"objective":"private","constraints":[format!("Rule {expected}"),"hidden"],"next_step":"","outstanding_checks":[],"unresolved_effects":[]}})).await.unwrap().error_for_status().unwrap();
            }
            assert_eq!(post("learning", review).await.unwrap().status(), 404);
        } else {
            let response = post("learning", review.clone()).await.unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(response.headers()["cache-control"], "no-store");
            let mut expected = json!({"revision":2});
            if mode == "suggest" {
                expected["draft"] = json!({"constraint":0,"addition":"Rule 1","status":"pending"});
            }
            assert_eq!(
                response.json::<Value>().await.unwrap(),
                json!({"binding":binding,"mode":mode,"review":expected})
            );
            for (field, value, code) in [
                ("mode", json!("suggest"), 422),
                ("owner", json!("bob"), 422),
                ("binding", json!("old"), 412),
                ("expected", json!(1), 409),
            ] {
                let mut invalid = review.clone();
                invalid[field] = value;
                assert_eq!(post("learning", invalid).await.unwrap().status(), code);
            }
            assert_eq!(
                client
                    .post(format!("{origin}/api/task/learning"))
                    .json(&review)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                403
            );
            assert_eq!(
                load().await.unwrap().json::<Value>().await.unwrap(),
                current
            );
        }
        let retain = json!({"action":"retain","binding":binding,"expected":2,"constraint":0});
        if mode != "suggest" {
            assert_eq!(
                post("learning/proposals", retain).await.unwrap().status(),
                404
            );
        } else {
            for (field, value, code) in [
                ("binding", json!("old"), 412),
                ("expected", json!(1), 409),
                ("addition", json!("forged"), 422),
            ] {
                let mut invalid = retain.clone();
                invalid[field] = value;
                assert_eq!(
                    post("learning/proposals", invalid).await.unwrap().status(),
                    code
                );
            }
            assert_eq!(
                client
                    .post(format!("{origin}/api/task/learning/proposals"))
                    .json(&retain)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                403
            );
            let response = post("learning/proposals", retain.clone())
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            assert_eq!(response.headers()["cache-control"], "no-store");
            let receipt = response.json::<Value>().await.unwrap();
            let id = receipt["id"].as_str().unwrap();
            assert_eq!(
                receipt,
                json!({"binding":binding,"id":id,"status":"pending"})
            );
            assert_eq!(
                post("learning/proposals", retain.clone())
                    .await
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap(),
                receipt
            );
            let evaluate = || post("learning/evaluate", json!({"binding":binding,"id":id}));
            assert_eq!(
                post(
                    "learning/evaluate",
                    json!({"binding":binding,"id":id,"eligible":true})
                )
                .await
                .unwrap()
                .status(),
                422
            );
            let response = evaluate().await.unwrap().error_for_status().unwrap();
            assert_eq!(response.headers()["cache-control"], "no-store");
            let result = response.json::<Value>().await.unwrap();
            assert_eq!(result["report"]["eligible"], true);
            assert_eq!(result["report"]["proposal"], id);
            assert_eq!(result["report"]["results"][0]["baseline"], "fail");
            assert_eq!(result["report"]["results"][0]["candidate"], "pass");
            assert_eq!(result["pins"][0]["name"], "base");
            assert_eq!(result["pins"][1]["digest"], result["report"]["base_digest"]);
            assert_eq!(result["suite_digest"].as_str().unwrap().len(), 64);
            assert!(!result.to_string().contains("Keep original"));
            assert!(!result.to_string().contains("Rule 1"));
            let reviewed = result["evidence_digest"].as_str().unwrap();
            assert_eq!(reviewed.len(), 64);
            let recheck = |digest: &str| {
                post(
                    "learning/evaluate",
                    json!({"binding":binding,"id":id,"reviewed_digest":digest}),
                )
            };
            assert_eq!(
                recheck(reviewed)
                    .await
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap(),
                result
            );
            assert_eq!(recheck(&"0".repeat(64)).await.unwrap().status(), 409);
            let owner_digest = result["owner_digest"]
                .as_str()
                .expect("stable owner digest");
            let checks = std::fs::read_to_string(base.join("lesson-checks.json")).unwrap();
            let decide = |args: &[&str]| {
                let mut cmd = Command::new(env!("CARGO_BIN_EXE_mjx-acp-server"));
                cmd.current_dir(base).kill_on_drop(true).args([
                    "--task-store-dir",
                    "private",
                    "--task-scope",
                    "alice",
                    "reviewer",
                    "audit",
                ]);
                if args[0] != "--rollback-lesson" {
                    cmd.args([
                        "--skills-dir",
                        "skills",
                        "--learning",
                        "suggest",
                        "--lesson-checks",
                        &checks,
                    ]);
                }
                cmd.args(args);
                async move {
                    tokio::time::timeout(Duration::from_secs(15), cmd.output())
                        .await
                        .unwrap()
                        .unwrap()
                }
            };
            let approve = |digest: &str| decide(&["--approve-lesson", id, digest]);
            let activate = || decide(&["--activate-lesson", id, owner_digest, "0"]);
            assert!(!activate().await.status.success());
            assert!(!approve(reviewed).await.status.success());
            let original = std::fs::read(&dependency).unwrap();
            let mut changed = original.clone();
            changed.extend_from_slice(b"\nchanged");
            std::fs::write(&dependency, changed).unwrap();
            assert!(!approve(owner_digest).await.status.success());
            assert_eq!(recheck(reviewed).await.unwrap().status(), 409);
            assert_eq!(evaluate().await.unwrap().status(), 409);
            std::fs::write(&dependency, original).unwrap();
            let decision = approve(owner_digest).await;
            assert!(
                decision.status.success(),
                "{}",
                String::from_utf8_lossy(&decision.stderr)
            );
            assert!(String::from_utf8_lossy(&decision.stdout).contains("approved, not activated"));
            let base_file = base.join("skills/review/SKILL.md");
            let before = std::fs::read(&base_file).unwrap();
            assert!(
                !decide(&["--activate-lesson", id, reviewed, "0"])
                    .await
                    .status
                    .success()
            );
            let active = activate().await;
            assert!(
                active.status.success(),
                "{}",
                String::from_utf8_lossy(&active.stderr)
            );
            assert!(String::from_utf8_lossy(&active.stdout).contains("activated version 1"));
            assert!(!activate().await.status.success());
            let route = "learning/version";
            let head = json!({"binding":binding,"skill":"review"});
            let pinned = json!({"binding":binding,"skill":"review","pin":{"version":1,"digest":result["report"]["candidate_digest"]}});
            let loaded = post(route, head.clone()).await.unwrap();
            assert_eq!(loaded.status(), 200);
            assert_eq!(loaded.headers()["cache-control"], "no-store");
            let loaded = loaded.json::<Value>().await.unwrap();
            assert_eq!(loaded["pin"], pinned["pin"]);
            assert_eq!(loaded["pins"][0], result["pins"][0]);
            assert_eq!(loaded["pins"][1]["digest"], pinned["pin"]["digest"]);
            assert_eq!(loaded["instructions"], "Keep original\n\nRule 1\n");
            assert_eq!(loaded["active"], true);
            let mut wrong = pinned.clone();
            wrong["pin"]["digest"] = json!("wrong");
            assert_eq!(post(route, wrong).await.unwrap().status(), 409);
            let original = std::fs::read(&dependency).unwrap();
            std::fs::write(&dependency, "changed").unwrap();
            assert_eq!(post(route, pinned.clone()).await.unwrap().status(), 409);
            std::fs::write(&dependency, original).unwrap();
            assert!(
                !decide(&["--rollback-lesson", "review", "0"])
                    .await
                    .status
                    .success()
            );
            let rollback = decide(&["--rollback-lesson", "review", "1"]).await;
            assert!(
                rollback.status.success(),
                "{}",
                String::from_utf8_lossy(&rollback.stderr)
            );
            assert!(
                String::from_utf8_lossy(&rollback.stdout).contains("restored base at version 2")
            );
            assert_eq!(std::fs::read(base_file).unwrap(), before);
            let restored = post(route, head)
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap();
            assert_eq!(restored["pin"]["version"], 2);
            assert_eq!(restored["instructions"], "Keep original");
            assert_eq!(restored["active"], false);
            let historical = post(route, pinned.clone())
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap();
            assert_eq!(historical["instructions"], loaded["instructions"]);
            assert_eq!(historical["active"], false);
            let reject = json!({"action":"reject","binding":binding,"id":id});
            assert_eq!(
                post("learning/proposals", reject)
                    .await
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap(),
                json!({"binding":binding,"id":id,"status":"rejected"})
            );
            assert_eq!(post(route, pinned).await.unwrap().status(), 409);
            assert_eq!(evaluate().await.unwrap().status(), 409);
            assert_eq!(
                post("learning/proposals", retain).await.unwrap().status(),
                409
            );
            assert_eq!(
                load().await.unwrap().json::<Value>().await.unwrap(),
                current
            );
        }
        stop(server).await;
    }
}

#[tokio::test]
async fn scoped_checkpoint_survives_restart_without_accepting_scope_from_the_browser() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    for name in ["workspace", "private"] {
        std::fs::create_dir(base.join(name)).unwrap();
    }
    std::fs::write(
        base.join("mjx.toml"),
        "[workspace]\nroots=['workspace']\n[registry]\nurl='http://127.0.0.1:1/offline'\n",
    )
    .unwrap();
    let client = reqwest::Client::new();
    let post = |origin: &str, data: serde_json::Value| {
        client
            .post(format!("{origin}/api/task/checkpoint"))
            .header("origin", origin)
            .json(&data)
    };
    let (server, origin) = start(base, "audit").await;
    let initial = post(&origin, serde_json::json!({"action":"load"}))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let binding = initial["binding"].as_str().expect("missing server binding");
    let save = serde_json::json!({"action":"save", "binding":binding, "expected":0, "event":"one", "turn":"turn1", "state":{
        "objective":"review", "constraints":["read only"], "next_step":"verify", "outstanding_checks":[], "unresolved_effects":[]
    }});
    let load = serde_json::json!({"action":"load"});
    assert_eq!(
        client
            .post(format!("{origin}/api/task/checkpoint"))
            .header("origin", "https://other.invalid")
            .json(&save)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert!(
        post(&origin, serde_json::json!({"action":"load","owner":"bob"}))
            .send()
            .await
            .unwrap()
            .status()
            .is_client_error()
    );
    for _ in 0..2 {
        let saved = post(&origin, save.clone())
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        assert_eq!(saved["revision"], 1);
    }
    let mut correction = save.clone();
    correction["correction"] = true.into();
    correction["event"] = "correct".into();
    correction["state"]["objective"] = "corrected".into();
    assert_eq!(
        post(&origin, correction.clone())
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    correction["expected"] = 1.into();
    for _ in 0..2 {
        let receipt = post(&origin, correction.clone())
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        assert_eq!(receipt["revision"], 2);
    }
    let mut relabeled = correction.clone();
    relabeled["correction"] = false.into();
    assert_eq!(post(&origin, relabeled).send().await.unwrap().status(), 409);
    let mut conflict = save.clone();
    conflict["event"] = "two".into();
    assert_eq!(post(&origin, conflict).send().await.unwrap().status(), 409);
    stop(server).await;
    for (task, expected) in [("audit", 2), ("other", 0)] {
        let (server, origin) = start(base, task).await;
        // Use the correct revision for the new server. Only the old binding is stale.
        let mut stale = save.clone();
        stale["expected"] = expected.into();
        stale["event"] = "stale-draft".into();
        assert_eq!(post(&origin, stale).send().await.unwrap().status(), 412);
        let response = post(&origin, load.clone()).send().await.unwrap();
        assert_eq!(response.headers()["cache-control"], "no-store");
        let result = response.json::<serde_json::Value>().await.unwrap();
        assert_eq!(result["revision"], expected);
        if expected == 2 {
            assert_eq!(result["state"], correction["state"]);
        } else {
            assert!(result["state"].is_null());
        }
        stop(server).await;
    }
}
