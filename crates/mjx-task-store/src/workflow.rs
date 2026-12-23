//! Durable ordered stage gates. Only trusted runtime code may construct actions;
//! neither an agent response nor browser JSON is verification evidence.
use crate::{BoundTask, StoreError, TaskKey};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

pub(crate) const MIGRATION: &str = "CREATE TABLE workflow_events (
    owner TEXT NOT NULL, bot TEXT NOT NULL, project TEXT NOT NULL, task TEXT NOT NULL,
    sequence INTEGER NOT NULL CHECK(sequence > 0), recorded_at INTEGER NOT NULL,
    state TEXT NOT NULL, PRIMARY KEY(owner,bot,project,task,sequence)
) STRICT;
PRAGMA user_version = 6;";

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Running,
    AwaitingEvidence,
    AwaitingApproval,
    Verified,
    Complete,
    Blocked,
    Failed,
    Cancelled,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail,
    Unknown,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Evidence {
    #[serde(default)]
    pub attempt: String,
    pub stage: String,
    pub task_revision: i64,
    pub artifact: [u8; 32],
    pub verifier: String,
    pub verdict: Verdict,
    /// Exclusive Unix timestamp, checked at verification and completion.
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gate {
    pub stage: String,
    pub verifier: String,
    pub artifact: [u8; 32],
    pub approval: bool,
}

/// Client-reported context at start, never evidence or a permission grant.
/// The immutable scoped bot revision contains the historical skill lock.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attribution {
    pub agent: String,
    pub bot: String,
    pub revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lesson: Option<LessonPin>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LessonPin {
    pub skill: String,
    pub version: i64,
    pub digest: String,
}

impl LessonPin {
    fn validate(
        &self,
        db: &Connection,
        key: TaskKey<'_>,
        lock: Option<&crate::SkillLock>,
    ) -> Result<(), StoreError> {
        let lock = lock.ok_or(StoreError::Conflict)?;
        if lock.requested.as_slice() != std::slice::from_ref(&self.skill) {
            return Err(StoreError::Conflict);
        }
        // A running session may still use an approved version after rollback.
        // Never substitute the current head or accept a base-only rollback row.
        let pins: String = db.query_row(
            "SELECT v.pins FROM lesson_versions v JOIN lesson_approvals a
             USING(owner,bot,project,task,proposal) JOIN lesson_proposals p USING(owner,bot,project,task)
             WHERE v.owner=?1 AND v.bot=?2 AND v.project=?3 AND v.task=?4
               AND v.skill=?5 AND v.version=?6 AND v.digest=?7 AND v.addition IS NOT NULL
               AND p.id=v.proposal AND p.rejected=0",
            params![key.owner,key.bot,key.project,key.task,self.skill,self.version,self.digest],
            |row| row.get(0),
        ).optional()?.ok_or(StoreError::Conflict)?;
        if serde_json::from_str::<Vec<mjx_skills::Pin>>(&pins)? != lock.pins {
            return Err(StoreError::Conflict);
        }
        Ok(())
    }
}

/// Optional reporting label, never a source of workflow policy.
#[derive(Debug, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct TaskClass(String);

impl TryFrom<String> for TaskClass {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if !(1..=64).contains(&value.len())
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err("invalid task class");
        }
        Ok(Self(value))
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Stage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_class: Option<TaskClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<Attribution>,
    pub sequence: i64,
    #[serde(default)]
    pub plan: Vec<Gate>,
    #[serde(default)]
    pub position: usize,
    #[serde(default)]
    pub approved_at: Option<i64>,
    #[serde(default)]
    pub attempt: String,
    pub stage: String,
    pub task_revision: i64,
    pub artifact: [u8; 32],
    pub verifier: String,
    pub phase: Phase,
    pub evidence: Option<Evidence>,
    pub reason: Option<String>,
}

pub enum Action {
    Start {
        stage: String,
        verifier: String,
        artifact: [u8; 32],
    },
    StartPlan(Vec<Gate>),
    StartReported {
        plan: Vec<Gate>,
        attribution: Option<Attribution>,
        task_class: Option<TaskClass>,
    },
    EndTurn,
    Verify(Evidence),
    /// Explicit decision on the current sequence, with a freshly read artifact.
    Approve([u8; 32]),
    Complete([u8; 32]),
    ArtifactUnavailable,
    Cancel,
    Fail,
}

impl Stage {
    fn begin(
        plan: Vec<Gate>,
        position: usize,
        revision: i64,
        sequence: i64,
        attribution: Option<Attribution>,
        task_class: Option<TaskClass>,
    ) -> Result<Self, StoreError> {
        let gate = plan.get(position).ok_or(StoreError::Conflict)?;
        Ok(Self {
            task_class,
            attribution,
            sequence,
            position,
            task_revision: revision,
            stage: gate.stage.clone(),
            verifier: gate.verifier.clone(),
            artifact: gate.artifact,
            plan,
            approved_at: None,
            evidence: None,
            reason: None,
            attempt: uuid::Uuid::new_v4().to_string(),
            phase: Phase::Running,
        })
    }

    fn requires_approval(&self) -> bool {
        self.plan
            .get(self.position)
            .is_some_and(|gate| gate.approval)
    }

    fn check(&mut self, revision: i64, actual: [u8; 32], now: i64, success: Phase) {
        let reason = match &self.evidence {
            _ if self.task_revision != revision => "Task changed; restart the stage",
            _ if self.artifact != actual => "Artifact changed; recheck the current artifact",
            None => "Verification required",
            Some(e) if self.attempt.is_empty() || e.attempt != self.attempt => {
                "Evidence is for another attempt; run verification again"
            }
            Some(e) if e.stage != self.stage || e.task_revision != revision => {
                "Evidence is for another stage or task revision"
            }
            Some(e) if e.artifact != actual => "Evidence does not match the artifact",
            Some(e) if e.verifier != self.verifier => "Unexpected verifier",
            Some(e) if e.expires_at <= now => "Evidence expired; verify again",
            Some(e) if e.verdict != Verdict::Pass => "Verifier did not pass",
            Some(_) => {
                self.phase = success;
                self.reason = None;
                return;
            }
        };
        self.phase = Phase::Blocked;
        self.reason = Some(reason.into());
    }
}

fn latest(db: &Connection, key: TaskKey<'_>) -> Result<Option<Stage>, StoreError> {
    let state: Option<String> = db.query_row(
        "SELECT state FROM workflow_events WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 ORDER BY sequence DESC LIMIT 1",
        [key.owner,key.bot,key.project,key.task], |row| row.get(0),
    ).optional()?;
    Ok(state.map(|s| serde_json::from_str(&s)).transpose()?)
}

impl BoundTask {
    /// Historical state, not authority to execute or advance another stage.
    pub async fn workflow(&self) -> Result<Option<Stage>, StoreError> {
        self.submit(|store, key| latest(&store.0, key)).await
    }

    pub async fn transition(&self, expected: i64, action: Action) -> Result<Stage, StoreError> {
        self.submit(move |store,key| {
            let tx = store.0.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let previous = latest(&tx,key)?;
            if previous.as_ref().map_or(0, |s| s.sequence) != expected { return Err(StoreError::Conflict); }
            let (revision,now): (i64,i64) = tx.query_row(
                "SELECT revision, unixepoch() FROM checkpoints WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4",
                [key.owner,key.bot,key.project,key.task], |r| Ok((r.get(0)?,r.get(1)?)),
            ).optional()?.ok_or(StoreError::Conflict)?;
            let sequence = expected.checked_add(1).ok_or(StoreError::Conflict)?;
            let (action, attribution, task_class) = match action {
                Action::StartReported { plan, attribution, task_class } =>
                    (Action::StartPlan(plan), attribution, task_class),
                Action::Start { stage, verifier, artifact } => (Action::StartPlan(vec![Gate {
                    stage, verifier, artifact, approval: false,
                }]), None, None),
                other => (other, None, None),
            };
            if let Some(pin) = &attribution {
                if pin.bot != key.bot || pin.agent.is_empty() || pin.agent.len() > 128
                    || !pin.agent.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                { return Err(StoreError::Conflict); }
                let bot = crate::bots::read(&tx, key, Some(pin.revision))?
                    .filter(|bot| !bot.archived).ok_or(StoreError::Conflict)?;
                if let Some(lesson) = &pin.lesson {
                    lesson.validate(&tx, key, bot.definition.skills.as_ref())?;
                }
            }
            let mut state = match (previous, action) {
                (prior, Action::StartPlan(plan)) => {
                    let mut names = std::collections::HashSet::new();
                    if prior.is_some_and(|s| matches!(s.phase, Phase::Running | Phase::AwaitingEvidence | Phase::AwaitingApproval | Phase::Verified))
                        || !(1..=32).contains(&plan.len())
                        || plan.iter().any(|gate| !names.insert(gate.stage.as_str()) || [&gate.stage, &gate.verifier].iter().any(|s| s.trim().is_empty() || s.len()>128)) {
                        return Err(StoreError::Conflict);
                    }
                    Stage::begin(plan, 0, revision, sequence, attribution, task_class)?
                }
                (Some(mut s), Action::EndTurn) if s.phase == Phase::Running => { s.phase=Phase::AwaitingEvidence; s }
                (Some(mut s), Action::Verify(e)) if matches!(s.phase,Phase::AwaitingEvidence | Phase::Blocked) => {
                    s.approved_at = None;
                    s.evidence = Some(e);
                    let next = if s.requires_approval() { Phase::AwaitingApproval } else { Phase::Verified };
                    s.check(revision, s.artifact, now, next);
                    s
                }
                (Some(mut s), Action::Approve(actual)) if s.phase == Phase::AwaitingApproval && s.requires_approval() => {
                    s.check(revision, actual, now, Phase::Verified);
                    if s.phase == Phase::Verified { s.approved_at = Some(now); }
                    s
                }
                (Some(mut s), Action::ArtifactUnavailable) if matches!(s.phase, Phase::AwaitingEvidence | Phase::AwaitingApproval | Phase::Blocked | Phase::Verified) => {
                    s.approved_at = None;
                    s.phase = Phase::Blocked;
                    s.evidence = None;
                    s.reason = Some("Artifact unavailable; check its location and size, then verify again".into());
                    s
                }
                (Some(mut s), Action::Complete(actual)) if s.phase == Phase::Verified => {
                    if s.requires_approval() && s.approved_at.is_none() { return Err(StoreError::Conflict); }
                    s.check(revision,actual,now,Phase::Complete);
                    if s.phase == Phase::Complete && s.position + 1 < s.plan.len() {
                        Stage::begin(s.plan, s.position + 1, revision, sequence, s.attribution, s.task_class)?
                    } else {
                        if s.phase == Phase::Blocked { s.approved_at = None; }
                        s
                    }
                }
                (Some(mut s), end @ (Action::Cancel | Action::Fail)) if !matches!(s.phase,Phase::Complete | Phase::Cancelled | Phase::Failed) => {
                    s.phase=if matches!(end,Action::Cancel) { Phase::Cancelled } else { Phase::Failed };
                    s.reason=None;
                    s
                }
                _ => return Err(StoreError::Conflict),
            };
            state.sequence=sequence;
            tx.execute("INSERT INTO workflow_events(owner,bot,project,task,sequence,recorded_at,state) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![key.owner,key.bot,key.project,key.task,sequence,now,serde_json::to_string(&state)?])?;
            tx.commit()?;
            Ok(state)
        }).await
    }
}
