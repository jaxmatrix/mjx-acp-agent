//! Operator-defined exact-file verification. No client-supplied paths or verdicts.
use super::{Binding, check_origin, status};
use anyhow::{Result, ensure};
use axum::{
    Extension, Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    routing::post,
};
use mjx_task_store::workflow::{Action, Evidence, Gate, Phase, Stage, Verdict};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::HashSet,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) enum WorkflowPolicy<'a> {
    Single(&'a Path, &'a str),
    Ordered(&'a str),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    file: String,
    sha256: String,
    #[serde(default)]
    approval: bool,
}

struct Policy {
    root: PathBuf,
    gates: Vec<Gate>,
}

impl Policy {
    fn matches(&self, stage: &Stage) -> bool {
        let legacy = stage.plan.is_empty() && self.gates.len() == 1 && !self.gates[0].approval;
        (legacy || stage.plan == self.gates)
            && self.gates.get(stage.position).is_some_and(|gate| {
                stage.stage == gate.stage
                    && stage.artifact == gate.artifact
                    && stage.verifier == gate.verifier
            })
    }

    async fn check(&self, stage: &Stage, command: Command) -> Result<Action, StatusCode> {
        if !matches!(
            (&command, &stage.phase),
            (Command::Complete, Phase::Verified)
                | (Command::Approve, Phase::AwaitingApproval)
                | (Command::Verify, Phase::AwaitingEvidence | Phase::Blocked)
        ) {
            return Err(StatusCode::CONFLICT);
        }
        let path = self.root.join(&stage.stage);
        let root = self.root.clone();
        let actual = tokio::task::spawn_blocking(move || {
            mjx_workspace::fs::artifact_digest(&[root], &path, 64 * 1024 * 1024)
        })
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let Ok(digest) = actual else {
            return Ok(Action::ArtifactUnavailable);
        };
        match command {
            Command::Complete => Ok(Action::Complete(digest)),
            Command::Approve => Ok(Action::Approve(digest)),
            Command::Verify => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
                    .as_secs() as i64;
                Ok(Action::Verify(Evidence {
                    attempt: stage.attempt.clone(),
                    stage: stage.stage.clone(),
                    task_revision: stage.task_revision,
                    artifact: digest,
                    verifier: "sha256".into(),
                    verdict: if digest == stage.artifact {
                        Verdict::Pass
                    } else {
                        Verdict::Fail
                    },
                    expires_at: now + 300,
                }))
            }
            _ => Err(StatusCode::CONFLICT),
        }
    }
}

pub(super) fn router(root: &Path, config: WorkflowPolicy<'_>) -> Result<Router<Binding>> {
    let rules: Vec<Rule> = match config {
        WorkflowPolicy::Single(file, sha256) => vec![Rule {
            file: file.to_str().unwrap_or_default().into(),
            sha256: sha256.into(),
            approval: false,
        }],
        WorkflowPolicy::Ordered(raw) => serde_json::from_str(raw)?,
    };
    ensure!(
        (1..=32).contains(&rules.len()),
        "workflow needs 1–32 stages"
    );
    let mut seen = HashSet::new();
    let mut gates = Vec::new();
    for rule in rules {
        let path = Path::new(&rule.file);
        ensure!(
            !rule.file.trim().is_empty()
                && rule.file.len() <= 128
                && !rule.file.contains('\0')
                && path
                    .components()
                    .all(|part| matches!(part, Component::Normal(_))),
            "invalid relative artifact path"
        );
        ensure!(seen.insert(path.to_owned()), "duplicate workflow artifact");
        let mut artifact = [0; 32];
        hex::decode_to_slice(&rule.sha256, &mut artifact)?;
        gates.push(Gate {
            stage: rule.file,
            artifact,
            verifier: "sha256".into(),
            approval: rule.approval,
        });
    }
    let policy = Policy {
        root: root.to_owned(),
        gates,
    };
    Ok(Router::new()
        .route("/api/task/workflow", post(handle))
        .layer(Extension(Arc::new(policy))))
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Command {
    Load,
    Start,
    Submit,
    Verify,
    Approve,
    Complete,
    Cancel,
    Fail,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    action: Command,
    binding: Option<String>,
    expected: Option<i64>,
    task_class: Option<mjx_task_store::workflow::TaskClass>,
    attribution: Option<mjx_task_store::workflow::Attribution>,
}

async fn handle(
    State(scope): State<Binding>,
    Extension(policy): Extension<Arc<Policy>>,
    headers: HeaderMap,
    Json(request): Json<Request>,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    check_origin(&scope, &headers)?;
    if !matches!(request.action, Command::Load)
        && request.binding.as_ref() != Some(&scope.generation)
    {
        return Err(StatusCode::PRECONDITION_FAILED);
    }
    if (request.attribution.is_some() || request.task_class.is_some())
        && !matches!(request.action, Command::Start)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut current = scope.task.workflow().await.map_err(status)?;
    if !matches!(request.action, Command::Load) {
        let sequence = request.expected.ok_or(StatusCode::BAD_REQUEST)?;
        if sequence != current.as_ref().map_or(0, |s| s.sequence) {
            return Err(StatusCode::CONFLICT);
        }
        let action = match request.action {
            Command::Load => unreachable!(),
            Command::Start => Action::StartReported {
                plan: policy.gates.clone(),
                attribution: request.attribution,
                task_class: request.task_class,
            },
            Command::Cancel => Action::Cancel,
            Command::Fail => Action::Fail,
            command => {
                let stage = current
                    .as_ref()
                    .filter(|s| policy.matches(s))
                    .ok_or(StatusCode::CONFLICT)?;
                if matches!(command, Command::Submit) {
                    Action::EndTurn
                } else {
                    policy.check(stage, command).await?
                }
            }
        };
        current = Some(
            scope
                .task
                .transition(sequence, action)
                .await
                .map_err(status)?,
        );
    }
    let count = policy.gates.len();
    let result = match current {
        None => {
            json!({"binding":scope.generation, "phase":"ready", "sequence":0,"artifact":policy.gates[0].stage,
                      "position":1,"count":count,"approval":policy.gates[0].approval})
        }
        Some(stage) => {
            let matches_policy = policy.matches(&stage);
            let position = if matches_policy { stage.position } else { 0 };
            let gate = &policy.gates[position];
            let phase = if matches_policy {
                stage.phase
            } else {
                Phase::Blocked
            };
            let reason = if matches_policy {
                stage.reason
            } else {
                Some("Verification policy changed; cancel any active attempt and restart".into())
            };
            json!({"binding":scope.generation,"sequence":stage.sequence,"phase":phase,"reason":reason,
                "artifact":gate.stage,"position":position+1,"count":count,"approval":gate.approval,
                "approved_at":stage.approved_at,"task_revision":stage.task_revision,"attempt":stage.attempt,
                "attribution":stage.attribution,"task_class":stage.task_class,
                "expires_at":stage.evidence.map(|e|e.expires_at)})
        }
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)))
}
