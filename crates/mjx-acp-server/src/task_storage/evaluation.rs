//! Structural checks only. No model calls, scripts, grants or publication.
use super::{Binding, LearningMode, check_origin, skills::Library, status};
use anyhow::{Result, ensure};
use axum::{
    Extension, Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    routing::post,
};
use mjx_task_store::{SkillLock, learning::evaluation::Case, workflow::Verdict};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{collections::HashSet, sync::Arc};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Suite {
    skill: String,
    cases: Vec<Check>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Check {
    id: String,
    target: bool,
    sha256: String,
}

struct Policy {
    suite: Suite,
    digest: String,
    lock: SkillLock,
}

fn load_policy(raw: &str, library: &Library) -> Result<Policy> {
    ensure!(raw.len() <= 32768, "lesson checks too large");
    let suite: Suite = serde_json::from_str(raw)?;
    let mut names = HashSet::new();
    let mut hashes = HashSet::new();
    ensure!(
        (2..=64).contains(&suite.cases.len())
            && suite.cases.iter().any(|c| c.target)
            && suite.cases.iter().any(|c| !c.target),
        "requires target and control cases"
    );
    for c in &suite.cases {
        ensure!(
            (1..=128).contains(&c.id.len())
                && c.id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                && names.insert(&c.id),
            "invalid or duplicate case ID"
        );
        ensure!(
            c.sha256.len() == 64
                && c.sha256
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                && hashes.insert(&c.sha256),
            "invalid or duplicate line digest"
        );
    }
    let pins = library.catalog().resolve(&[&suite.skill])?;
    ensure!(pins.len() <= 64, "too many skill dependencies");
    let lock = SkillLock {
        requested: vec![suite.skill.clone()],
        pins,
    };
    let policy = Policy {
        suite,
        lock,
        digest: hex::encode(Sha256::digest(raw)),
    };
    Ok(policy)
}

pub(super) fn router(raw: &str, library: &Library) -> Result<Router<Binding>> {
    let policy = load_policy(raw, library)?;
    Ok(Router::new()
        .route("/api/task/learning/evaluate", post(handle))
        .layer(Extension(Arc::new(policy))))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    binding: String,
    id: String,
    reviewed_digest: Option<String>,
}

async fn handle(
    State(scope): State<Binding>,
    Extension(policy): Extension<Arc<Policy>>,
    headers: HeaderMap,
    Json(request): Json<Request>,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    check_origin(&scope, &headers)?;
    if request.binding != scope.generation {
        return Err(StatusCode::PRECONDITION_FAILED);
    }
    let library = scope.skills.ok_or(StatusCode::CONFLICT)?;
    let candidate = prepare(&scope.task, library, policy.clone(), &request.id).await?;
    let response = tokio::task::spawn_blocking(move || {
        let report = evaluate(&policy, &candidate)?;
        let owner_digest = report.review_digest(&policy.digest, &policy.lock.pins).map_err(status)?;
        let mut snapshot = json!({"binding":request.binding,"suite_digest":policy.digest,"pins":policy.lock.pins,"report":report,"owner_digest":owner_digest});
        let digest = hex::encode(Sha256::digest(snapshot.to_string()));
        if request.reviewed_digest.is_some_and(|expected| expected != digest) {
            return Err(StatusCode::CONFLICT);
        }
        snapshot["evidence_digest"] = digest.into();
        Ok::<_,StatusCode>(snapshot)
    }).await.map_err(|_|StatusCode::SERVICE_UNAVAILABLE)??;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(response)))
}

async fn prepare(
    task: &mjx_task_store::BoundTask,
    library: Arc<Library>,
    policy: Arc<Policy>,
    id: &str,
) -> Result<mjx_task_store::learning::evaluation::Candidate, StatusCode> {
    let source = policy.clone();
    let index = policy
        .lock
        .pins
        .iter()
        .position(|pin| pin.name == policy.suite.skill)
        .ok_or(StatusCode::CONFLICT)?;
    let base = tokio::task::spawn_blocking(move || {
        let mut docs = library.documents(&source.lock)?;
        Ok::<_, StatusCode>(docs.swap_remove(index))
    })
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)??;
    task.prepare_lesson(LearningMode::Suggest, id, &policy.lock.pins[index], &base)
        .await
        .map_err(status)
}

fn evaluate<'a>(
    policy: &'a Policy,
    candidate: &'a mjx_task_store::learning::evaluation::Candidate,
) -> Result<mjx_task_store::learning::evaluation::Report<'a>, StatusCode> {
    let cases: Vec<_> = policy
        .suite
        .cases
        .iter()
        .map(|c| Case {
            id: &c.id,
            target: c.target,
        })
        .collect();
    // Hash each body once. Front matter cannot satisfy an instruction check.
    let mut cache = std::collections::HashMap::new();
    let report = candidate
        .evaluate(&cases, |case, doc| {
            let lines = cache.entry(doc.to_owned()).or_insert_with(|| {
                doc.lines()
                    .skip(1)
                    .skip_while(|line| *line != "---")
                    .skip(1)
                    .filter(|line| !line.trim().is_empty())
                    .map(|line| hex::encode(Sha256::digest(line)))
                    .collect::<HashSet<_>>()
            });
            if policy
                .suite
                .cases
                .iter()
                .any(|c| c.id == case.id && lines.contains(&c.sha256))
            {
                Verdict::Pass
            } else {
                Verdict::Fail
            }
        })
        .map_err(status)?;
    Ok(report)
}

pub(super) async fn decide(
    task: &mjx_task_store::BoundTask,
    library: Arc<Library>,
    raw: &str,
    id: &str,
    digest: &str,
    activate_at: Option<i64>,
) -> Result<String> {
    let policy = Arc::new(load_policy(raw, &library)?);
    let candidate = prepare(task, library.clone(), policy.clone(), id)
        .await
        .map_err(|_| anyhow::anyhow!("proposal or skill unavailable"))?;
    let report =
        evaluate(&policy, &candidate).map_err(|_| anyhow::anyhow!("lesson checks failed"))?;
    library
        .documents(&policy.lock)
        .map_err(|_| anyhow::anyhow!("skill graph changed during review"))?;
    if let Some(expected) = activate_at {
        let version = task
            .activate_lesson(
                LearningMode::Suggest,
                &report,
                &policy.digest,
                &policy.lock.pins,
                digest,
                expected,
            )
            .await?;
        let saved = task.lesson_revision(&policy.suite.skill, None).await?;
        ensure!(
            saved.is_some_and(|row| row.version == version
                && row.addition.is_some()
                && row.pins == policy.lock.pins),
            "activation could not be confirmed"
        );
        return Ok(format!(
            "Lesson activated version {version} for {}",
            policy.suite.skill
        ));
    }
    task.approve_lesson(
        LearningMode::Suggest,
        &report,
        &policy.digest,
        &policy.lock.pins,
        digest,
    )
    .await?;
    ensure!(
        task.lesson_approved(id, digest).await?,
        "approval could not be confirmed"
    );
    Ok("Lesson approved, not activated".into())
}
