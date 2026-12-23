use super::{BoundTask, LearningMode, StoreError};
use serde::Serialize;

#[derive(Serialize)]
pub struct Recurrence {
    code: &'static str,
    examples: Vec<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    addition: Option<&'static str>,
}

impl BoundTask {
    /// One example per attempt in the latest 256 transitions. This is a
    /// historical signal, not permission to advance a stage or edit a skill.
    pub async fn recurring_failures(
        &self,
        mode: LearningMode,
        expected: i64,
    ) -> Result<Vec<Recurrence>, StoreError> {
        use crate::workflow::{Phase, Stage, Verdict};
        use rusqlite::params;
        use std::collections::{HashMap, HashSet};
        if mode == LearningMode::Off {
            return Ok(Vec::new());
        }
        self.submit(move |store,key| {
            let tx = store.0.transaction()?;
            let current:bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM checkpoints WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 AND revision=?5)",
                params![key.owner,key.bot,key.project,key.task,expected], |r| r.get(0))?;
            if !current {return Err(StoreError::Conflict);}
            let mut statement = tx.prepare(
                "SELECT sequence,recorded_at,state FROM workflow_events
                 WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 ORDER BY sequence DESC LIMIT 256")?;
            let mut rows = statement.query(params![key.owner,key.bot,key.project,key.task])?;
            let mut attempts = HashSet::new();
            let mut groups = HashMap::<_,Vec<i64>>::new();
            while let Some(row) = rows.next()? {
                let seq:i64 = row.get(0)?;
                let recorded:i64 = row.get(1)?;
                let state:Stage = serde_json::from_str(&row.get::<_,String>(2)?)?;
                if state.task_revision != expected || state.sequence != seq || state.phase != Phase::Blocked
                    || state.verifier != "sha256" || state.attempt.is_empty() {continue;}
                let Some(e) = state.evidence else {continue};
                if e.verdict != Verdict::Fail || e.attempt != state.attempt || e.stage != state.stage
                    || e.verifier != state.verifier || e.task_revision != expected || e.artifact == state.artifact
                    || e.expires_at <= recorded || !attempts.insert(state.attempt) {continue;}
                let group = (state.stage, state.artifact, serde_json::to_string(&state.attribution)?);
                let examples = groups.entry(group).or_default();
                if examples.len() < 5 { examples.push(seq); }
            }
            const RULE: &str = "Check the final artifact against the approved SHA-256 digest before submission. Report a mismatch without changing the expected digest.";
            let addition = if mode == LearningMode::Suggest {
                use sha2::{Digest, Sha256};
                let digest = Sha256::digest(RULE.as_bytes());
                let rejected: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM lesson_proposals WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 AND digest=?5 AND rejected=1)",
                    params![key.owner,key.bot,key.project,key.task,&digest[..]], |r| r.get(0))?;
                (!rejected).then_some(RULE)
            } else { None };
            let mut signals: Vec<_> = groups.into_values().filter(|ids| ids.len() >= 2).map(|examples| Recurrence {
                code:"sha256_mismatch", examples, addition,
            }).collect();
            signals.sort_by_key(|s| std::cmp::Reverse(s.examples[0]));
            Ok(signals)
        }).await
    }
}
