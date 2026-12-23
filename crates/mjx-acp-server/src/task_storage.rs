//! Operator-only opt-in. A viewer URL must never select a database.

mod evaluation;
mod packages;
mod skills;
mod versions;
mod workflow;
pub(super) use workflow::WorkflowPolicy;

use std::net::IpAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::{Json, Router, routing::post};
use mjx_task_store::{BoundTask, Checkpoint, Handoff, Outcome, StoreError, TaskKey, TaskWorker};
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecallRequest {
    binding: String,
    query: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ForgetRequest {
    binding: String,
    uri: String,
}

#[derive(Clone)]
struct Binding {
    task: BoundTask,
    skills: Option<std::sync::Arc<skills::Library>>,
    host: String,
    // A freshness check for open drafts, not a credential or a scope selector.
    generation: String,
}

use mjx_task_store::learning::LearningMode;

pub(super) fn parse_learning(value: &str) -> Result<LearningMode, String> {
    match value {
        "off" => Ok(LearningMode::Off),
        "observe" => Ok(LearningMode::Observe),
        "suggest" => Ok(LearningMode::Suggest),
        _ => Err("expected off, observe or suggest".into()),
    }
}

pub(super) struct Features<'a> {
    pub recall: Option<mjx_recall::Recall>,
    pub skill_paths: Option<(&'a Path, &'a Path)>,
    pub verifier: Option<WorkflowPolicy<'a>>,
    pub learning: LearningMode,
    pub lesson_checks: Option<&'a str>,
}

fn bind_task(
    worker: &TaskWorker,
    scope: &[String],
    roots: &[PathBuf],
) -> Result<(BoundTask, PathBuf)> {
    let [owner, bot, task] = scope else {
        anyhow::bail!("expected owner, bot and task")
    };
    ensure!(
        scope.iter().all(|s| !s.trim().is_empty()),
        "empty task scope"
    );
    let [root] = roots else {
        anyhow::bail!("--task-scope requires exactly one workspace root")
    };
    let project = root.canonicalize()?;
    ensure!(project.is_dir(), "task workspace is not a directory");
    let task = worker.bind(TaskKey {
        owner,
        bot,
        task,
        project: project.to_str().context("task root must be UTF-8")?,
    });
    Ok((task, project))
}

pub(super) async fn operator_decision(
    args: &super::Args,
    config: &super::Config,
) -> Result<String> {
    let roots = &config.workspace_roots;
    let web = args
        .web_dir
        .clone()
        .unwrap_or_else(|| config.base_dir.join("web/dist"));
    let scope = args.task_scope.as_deref().context("missing task scope")?;
    let worker = open(
        args.task_store_dir.as_deref(),
        config.bind.ip(),
        roots,
        &web,
    )
    .await?
    .context("missing task store")?;
    let result = async {
        let (task, _) = bind_task(&worker, scope, roots)?;
        if let Some([lessons, handoffs, confirm]) = args.prune_task_history.as_deref() {
            ensure!(
                scope.last() == Some(confirm),
                "confirmation must match the task ID"
            );
            let days = |value: &str| -> Result<Option<u32>> {
                if value == "keep" {
                    return Ok(None);
                }
                let count: u32 = value.parse().context("expected positive days or keep")?;
                ensure!(count > 0, "retention days must be positive");
                Ok(Some(count))
            };
            let (lessons, handoffs) = (days(lessons)?, days(handoffs)?);
            ensure!(
                lessons.is_some() || handoffs.is_some(),
                "choose a category to prune"
            );
            let (deleted, redacted) = task.prune_history(lessons, handoffs).await?;
            return Ok(format!(
                "Pruned locally: {deleted} lesson versions, {redacted} handoff destinations"
            ));
        }
        if let Some([expected, confirm]) = args.retire_task.as_deref() {
            ensure!(
                scope.last() == Some(confirm),
                "confirmation must match the task ID"
            );
            let revision: i64 = expected.parse().context("invalid expected revision")?;
            ensure!(revision > 0, "expected a saved checkpoint revision");
            task.retire_task(revision)
                .await
                .context("retirement refused; check revision and reconcile pending actions")?;
            ensure!(
                task.is_retired().await? && task.load().await?.is_none(),
                "retirement could not be confirmed"
            );
            return Ok("Task retired locally. No remote deletion performed.".into());
        }
        if let Some([skill, expected]) = args.rollback_lesson.as_deref() {
            let version = task
                .rollback_lesson(skill, expected.parse().context("invalid expected version")?)
                .await?;
            let saved = task.lesson_revision(skill, None).await?;
            ensure!(
                saved.is_some_and(|row| row.version == version
                    && row.addition.is_none()
                    && row
                        .pins
                        .iter()
                        .any(|pin| pin.name == *skill && pin.digest == row.digest)),
                "rollback could not be confirmed"
            );
            return Ok(format!(
                "Lesson restored base at version {version} for {skill}"
            ));
        }
        ensure!(
            args.learning == Some(LearningMode::Suggest),
            "approval and activation require --learning suggest"
        );
        let (id, digest, activate_at) = match (
            args.approve_lesson.as_deref(),
            args.activate_lesson.as_deref(),
        ) {
            (Some([id, digest]), None) => (id, digest, None),
            (None, Some([id, digest, version])) => (
                id,
                digest,
                Some(version.parse().context("invalid expected version")?),
            ),
            _ => anyhow::bail!("expected one lesson decision"),
        };
        let library = skills::Library::open(
            args.skills_dir
                .as_deref()
                .context("missing skills directory")?,
            roots,
            &web,
        )?;
        let checks = args
            .lesson_checks
            .as_deref()
            .context("missing lesson checks")?;
        evaluation::decide(
            &task,
            std::sync::Arc::new(library),
            checks,
            id,
            digest,
            activate_at,
        )
        .await
    }
    .await;
    worker.shutdown().await?;
    result
}

pub(super) fn routes(
    worker: &TaskWorker,
    scope: &[String],
    roots: &[PathBuf],
    address: std::net::SocketAddr,
    features: Features<'_>,
) -> Result<Router> {
    let Features {
        recall,
        skill_paths,
        verifier,
        learning,
        lesson_checks,
    } = features;
    let (task, project) = bind_task(worker, scope, roots)?;
    let mut router = Router::new();
    if learning != LearningMode::Off {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RecurrenceRequest {
            binding: String,
            expected: i64,
        }
        router = router.route(
            "/api/task/learning/recurring",
            post(move |State(scope): State<Binding>, headers: HeaderMap, Json(request): Json<RecurrenceRequest>| async move {
                check_origin(&scope, &headers)?;
                if request.binding != scope.generation { return Err(StatusCode::PRECONDITION_FAILED); }
                let signals = scope.task.recurring_failures(learning, request.expected).await.map_err(status)?;
                Ok(([(header::CACHE_CONTROL,"no-store")], Json(json!({"binding":scope.generation,"revision":request.expected,"signals":signals}))))
            }),
        );
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ReviewRequest {
            binding: String,
            expected: i64,
            constraint: Option<u32>,
        }
        router = router.route(
            "/api/task/learning",
            post(
                move |State(scope): State<Binding>,
                      headers: HeaderMap,
                      Json(request): Json<ReviewRequest>| async move {
                    check_origin(&scope, &headers)?;
                    if request.binding != scope.generation {
                        return Err(StatusCode::PRECONDITION_FAILED);
                    }
                    let mode = match learning {
                        LearningMode::Off => return Err(StatusCode::NOT_FOUND),
                        LearningMode::Observe => "observe",
                        LearningMode::Suggest => "suggest",
                    };
                    let review = scope
                        .task
                        .review_correction(
                            learning,
                            request.expected,
                            request.constraint.map(|n| n as usize),
                        )
                        .await
                        .map_err(status)?;
                    Ok((
                        [(header::CACHE_CONTROL, "no-store")],
                        Json(json!({"binding":scope.generation,"mode":mode,"review":review})),
                    ))
                },
            ),
        );
    }
    if learning == LearningMode::Suggest {
        router = router.route("/api/task/learning/proposals", post(proposal));
    }
    if let Some(policy) = verifier {
        router = router.merge(workflow::router(&project, policy)?);
    }
    let skills = skill_paths
        .map(|(root, web)| skills::Library::open(root, roots, web))
        .transpose()?
        .map(std::sync::Arc::new);
    if let Some(raw) = lesson_checks {
        ensure!(
            learning == LearningMode::Suggest,
            "--lesson-checks requires --learning suggest"
        );
        let library = skills
            .as_deref()
            .context("--lesson-checks requires --skills-dir")?;
        router = router.merge(evaluation::router(raw, library)?);
    }
    if let Some(library) = &skills {
        router = router.merge(library.clone().router());
        if learning == LearningMode::Suggest {
            router = router.route("/api/task/learning/version", post(versions::load));
        }
    }
    if let Some(provider) = recall {
        let provider = std::sync::Arc::new(provider);
        let grant = provider.clone();
        router = router.route("/api/task/recall/forget", post(move |State(scope): State<Binding>, headers: HeaderMap, Json(request): Json<ForgetRequest>| async move {
            check_origin(&scope, &headers)?;
            if request.binding != scope.generation { return Err(StatusCode::PRECONDITION_FAILED); }
            if !grant.permits(&request.uri) { return Err(StatusCode::FORBIDDEN); }
            scope.task.forget_source(&request.uri).await.map_err(status)?;
            Ok(([(header::CACHE_CONTROL,"no-store")], Json(json!({"binding":scope.generation,"hidden":true,"remote_deleted":false}))))
        }));
        router = router.route(
            "/api/task/recall",
            post(
                move |State(scope): State<Binding>,
                      headers: HeaderMap,
                      Json(request): Json<RecallRequest>| async move {
                    check_origin(&scope, &headers)?;
                    if request.binding != scope.generation {
                        return Err(StatusCode::PRECONDITION_FAILED);
                    }
                    let sources = match provider.search(&request.query).await {
                        Ok(sources) => sources,
                        Err(mjx_recall::RecallError::Query) => return Err(StatusCode::BAD_REQUEST),
                        Err(error) => {
                            let timed_out = matches!(error, mjx_recall::RecallError::Timeout);
                            scope
                                .task
                                .record_recall_failure(timed_out)
                                .await
                                .map_err(status)?;
                            return Err(StatusCode::SERVICE_UNAVAILABLE);
                        }
                    };
                    // Check after the provider returns so a slow result cannot undo a revocation.
                    let visible = scope
                        .task
                        .visible_sources(sources.iter().map(|s| s.uri.clone()).collect())
                        .await
                        .map_err(status)?;
                    let sources: Vec<_> = sources
                        .into_iter()
                        .filter(|s| visible.contains(&s.uri))
                        .collect();
                    Ok((
                        [(header::CACHE_CONTROL, "no-store")],
                        Json(json!({"binding":scope.generation,"sources":sources})),
                    ))
                },
            ),
        );
    }
    let binding = Binding {
        task,
        skills,
        host: address.to_string(),
        generation: uuid::Uuid::new_v4().to_string(),
    };
    Ok(router
        .route("/api/task/checkpoint", post(checkpoint))
        .route("/api/task/handoff", post(handoff))
        .route("/api/task/bot", post(bot_handler))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .merge(packages::router())
        .route_layer(axum::middleware::from_fn_with_state(
            binding.clone(),
            live_task,
        ))
        .with_state(binding))
}

/// An operator can retire the scope through a separate process. Check both
/// before doing work and before returning potentially slow provider results.
async fn live_task(
    State(scope): State<Binding>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<axum::response::Response, StatusCode> {
    check_origin(&scope, request.headers())?;
    if scope.task.is_retired().await.map_err(status)? {
        return Err(StatusCode::GONE);
    }
    let response = next.run(request).await;
    if scope.task.is_retired().await.map_err(status)? {
        return Err(StatusCode::GONE);
    }
    Ok(response)
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum Action {
    Load {},
    Save {
        binding: String,
        event: String,
        turn: String,
        expected: i64,
        #[serde(default)]
        correction: bool,
        state: Box<Checkpoint>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum ProposalAction {
    Retain {
        binding: String,
        expected: i64,
        constraint: u32,
    },
    Reject {
        binding: String,
        id: String,
    },
}

async fn proposal(
    State(scope): State<Binding>,
    headers: HeaderMap,
    Json(action): Json<ProposalAction>,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    check_origin(&scope, &headers)?;
    let (ProposalAction::Retain { binding, .. } | ProposalAction::Reject { binding, .. }) = &action;
    if binding != &scope.generation {
        return Err(StatusCode::PRECONDITION_FAILED);
    }
    let (id, outcome) = match action {
        ProposalAction::Retain {
            expected,
            constraint,
            ..
        } => {
            let id = scope
                .task
                .retain_proposal(LearningMode::Suggest, expected, constraint as usize)
                .await
                .map_err(status)?;
            (id, "pending")
        }
        ProposalAction::Reject { id, .. } => {
            scope
                .task
                .reject_proposal(LearningMode::Suggest, &id)
                .await
                .map_err(status)?;
            (id, "rejected")
        }
    };
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"binding":scope.generation,"id":id,"status":outcome})),
    ))
}

fn check_origin(binding: &Binding, headers: &HeaderMap) -> Result<(), StatusCode> {
    // Browser isolation, not authentication. Only support the exact loopback origin.
    let origin = format!("http://{}", binding.host);
    if headers
        .get(header::HOST)
        .is_none_or(|v| v != binding.host.as_str())
        || headers
            .get(header::ORIGIN)
            .is_none_or(|v| v != origin.as_str())
    {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum BotAction {
    Load {
        revision: Option<i64>,
    },
    Save {
        binding: String,
        expected: i64,
        definition: mjx_task_store::BotDefinition,
    },
    Archive {
        binding: String,
        expected: i64,
        archived: bool,
    },
    Clone {
        binding: String,
        expected: i64,
        name: String,
    },
}

async fn bot_handler(
    State(scope): State<Binding>,
    headers: HeaderMap,
    Json(action): Json<BotAction>,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    check_origin(&scope, &headers)?;
    match &action {
        BotAction::Load { .. } => {}
        BotAction::Save { binding, .. }
        | BotAction::Archive { binding, .. }
        | BotAction::Clone { binding, .. } => {
            if binding != &scope.generation {
                return Err(StatusCode::PRECONDITION_FAILED);
            }
        }
    }
    let bot = match action {
        BotAction::Load { revision } => scope.task.bot(revision).await.map_err(status)?,
        BotAction::Save {
            expected,
            definition,
            ..
        } => {
            let definition = if definition.skills.is_some() {
                let library = scope.skills.ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
                tokio::task::spawn_blocking(move || {
                    if let Some(lock) = &definition.skills {
                        library.checked(&lock.requested, &lock.pins)?;
                    }
                    Ok::<_, StatusCode>(definition)
                })
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)??
            } else {
                definition
            };
            Some(
                scope
                    .task
                    .save_bot(expected, definition)
                    .await
                    .map_err(status)?,
            )
        }
        BotAction::Archive {
            expected, archived, ..
        } => Some(
            scope
                .task
                .archive_bot(expected, archived)
                .await
                .map_err(status)?,
        ),
        BotAction::Clone { expected, name, .. } => {
            Some(scope.task.clone_bot(expected, name).await.map_err(status)?)
        }
    };
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"binding":scope.generation,"bot":bot})),
    ))
}

async fn checkpoint(
    State(binding): State<Binding>,
    headers: HeaderMap,
    Json(action): Json<Action>,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    check_origin(&binding, &headers)?;
    let result = match action {
        Action::Load {} => match binding.task.load().await.map_err(status)? {
            Some((revision, state)) => {
                json!({"binding": binding.generation, "revision": revision, "state": state})
            }
            None => json!({"binding": binding.generation, "revision": 0, "state": null}),
        },
        Action::Save {
            binding: generation,
            event,
            turn,
            expected,
            correction,
            state,
        } => {
            if generation != binding.generation {
                return Err(StatusCode::PRECONDITION_FAILED);
            }
            if expected < 0
                || (correction && expected == 0)
                || [&event, &turn]
                    .iter()
                    .any(|s| s.trim().is_empty() || s.len() > 128)
            {
                return Err(StatusCode::BAD_REQUEST);
            }
            let revision = binding
                .task
                .record_edit(&event, &turn, expected, *state, correction)
                .await
                .map_err(status)?;
            json!({"revision": revision})
        }
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)))
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum HandoffAction {
    Load {},
    Begin {
        binding: String,
        intent: Handoff,
    },
    Finish {
        binding: String,
        id: String,
        outcome: Outcome,
    },
    Reconcile {
        binding: String,
        id: String,
    },
}

/// Acknowledgements name the operation that committed, not whichever receipt
/// happens to be newest when a second viewer reads the database.
async fn handoff(
    State(scope): State<Binding>,
    headers: HeaderMap,
    Json(action): Json<HandoffAction>,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    check_origin(&scope, &headers)?;
    let require_current = |binding: &str| {
        if binding == scope.generation {
            Ok(())
        } else {
            Err(StatusCode::PRECONDITION_FAILED)
        }
    };
    let result = match action {
        HandoffAction::Load {} => {
            let receipt = scope.task.last_handoff().await.map_err(status)?;
            json!({"binding":scope.generation, "receipt":receipt})
        }
        HandoffAction::Begin { binding, intent } => {
            require_current(&binding)?;
            let id = intent.id.clone();
            scope.task.begin_handoff(intent).await.map_err(status)?;
            json!({"binding":binding, "id":id})
        }
        HandoffAction::Finish {
            binding,
            id,
            outcome,
        } => {
            require_current(&binding)?;
            if matches!(outcome, Outcome::Reconciled | Outcome::Uncertain) {
                return Err(StatusCode::UNPROCESSABLE_ENTITY);
            }
            scope
                .task
                .finish_handoff(&id, outcome)
                .await
                .map_err(status)?;
            json!({"binding":binding, "id":id})
        }
        HandoffAction::Reconcile { binding, id } => {
            require_current(&binding)?;
            scope
                .task
                .finish_handoff(&id, Outcome::Reconciled)
                .await
                .map_err(status)?;
            json!({"binding":binding, "id":id})
        }
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)))
}

fn status(error: StoreError) -> StatusCode {
    match error {
        StoreError::InvalidBot | StoreError::InvalidHandoff => StatusCode::UNPROCESSABLE_ENTITY,
        StoreError::Conflict | StoreError::EventMismatch => StatusCode::CONFLICT,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

pub(super) async fn open(
    directory: Option<&Path>,
    ip: IpAddr,
    roots: &[PathBuf],
    web: &Path,
) -> Result<Option<TaskWorker>> {
    let Some(directory) = directory else {
        return Ok(None);
    };
    ensure!(ip.is_loopback(), "task storage requires a loopback bind");
    let private = directory
        .canonicalize()
        .context("resolve --task-store-dir")?;
    ensure!(private.is_dir(), "--task-store-dir must be a directory");
    for root in roots
        .iter()
        .map(PathBuf::as_path)
        .chain(web.try_exists()?.then_some(web))
    {
        let root = root
            .canonicalize()
            .context("resolve served root for task storage")?;
        ensure!(
            !private.starts_with(root),
            "task storage must be outside workspace and web roots"
        );
    }
    for name in [
        "tasks.sqlite",
        "tasks.sqlite-wal",
        "tasks.sqlite-shm",
        "tasks.sqlite-journal",
    ] {
        match private.join(name).symlink_metadata() {
            Ok(meta) => ensure!(
                meta.is_file(),
                "task storage cannot use links or special files"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    let worker = TaskWorker::open(&private.join("tasks.sqlite"))
        .await
        .context("open task storage")?;
    Ok(Some(worker))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Args;
    use clap::Parser;

    #[tokio::test]
    async fn task_storage_requires_explicit_local_opt_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let web = path.join("missing-web");
        let local = "127.0.0.1".parse().unwrap();
        let args = Args::try_parse_from(["server"]).unwrap();
        assert!(
            open(args.task_store_dir.as_deref(), local, &[], &web)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            open(Some(path), "0.0.0.0".parse().unwrap(), &[], &web)
                .await
                .is_err()
        );
        assert!(!path.join("tasks.sqlite").exists());
        let args =
            Args::try_parse_from(["server", "--task-store-dir", path.to_str().unwrap()]).unwrap();
        let worker = open(args.task_store_dir.as_deref(), local, &[], &web)
            .await
            .unwrap()
            .unwrap();
        worker.shutdown().await.unwrap();
        assert!(path.join("tasks.sqlite").is_file());
    }

    #[tokio::test]
    async fn task_storage_refuses_workspace_and_static_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let child = root.join("private");
        std::fs::create_dir(&child).unwrap();
        let local = "::1".parse().unwrap();
        assert!(open(Some(&child), local, &[], root).await.is_err());
        assert!(
            open(Some(&child), local, &[root.to_owned()], &root.join("dist"))
                .await
                .is_err()
        );
        assert!(!child.join("tasks.sqlite").exists());
    }
}
