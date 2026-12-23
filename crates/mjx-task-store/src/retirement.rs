//! Permanent logical retirement of a single task. Never remove project-wide
//! recall exclusions or bot definitions shared with other tasks.
use crate::{BoundTask, StoreError, TaskKey};
use rusqlite::{Connection, TransactionBehavior, params};
use sha2::{Digest, Sha256};

pub(crate) const MIGRATION: &str = "CREATE TABLE retired_tasks (
    digest BLOB PRIMARY KEY CHECK(length(digest)=32)
) STRICT; PRAGMA user_version=12;";

fn fingerprint(key: TaskKey<'_>) -> [u8; 32] {
    let mut hash = Sha256::new();
    for part in [key.owner, key.bot, key.project, key.task] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize().into()
}

fn is_retired(db: &Connection, key: TaskKey<'_>) -> Result<bool, StoreError> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM retired_tasks WHERE digest=?1)",
        [&fingerprint(key)[..]],
        |r| r.get(0),
    )?)
}

/// Check inside the writer's transaction. A different worker may have retired
/// the task since the caller acquired its handle.
pub(crate) fn ensure_live(db: &Connection, key: TaskKey<'_>) -> Result<(), StoreError> {
    if is_retired(db, key)? {
        return Err(StoreError::Conflict);
    }
    Ok(())
}

impl BoundTask {
    /// One-shot local retention. Keep the head (including a rollback marker)
    /// so that old version numbers cannot be reused. Keep handoff IDs for
    /// replay protection, and never redact an unresolved destination.
    pub async fn prune_history(
        &self,
        lesson_days: Option<u32>,
        handoff_days: Option<u32>,
    ) -> Result<(usize, usize), StoreError> {
        if (lesson_days.is_none() && handoff_days.is_none())
            || lesson_days == Some(0)
            || handoff_days == Some(0)
        {
            return Err(StoreError::Conflict);
        }
        self.submit(move |store, key| {
            let tx = store.0.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_live(&tx, key)?;
            let now: i64 = tx.query_row("SELECT unixepoch()", [], |row| row.get(0))?;
            let cutoff = |days: u32| now - i64::from(days) * 86400;
            let lessons = match lesson_days {
                None => 0,
                Some(days) => tx.execute(
                    "DELETE FROM lesson_versions AS old
                     WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 AND recorded_at < ?5
                       AND EXISTS (SELECT 1 FROM lesson_versions AS newer
                         WHERE newer.owner=old.owner AND newer.bot=old.bot AND newer.project=old.project
                           AND newer.task=old.task AND newer.skill=old.skill AND newer.version>old.version)",
                    params![key.owner,key.bot,key.project,key.task,cutoff(days)],
                )?,
            };
            let destinations = match handoff_days {
                None => 0,
                Some(days) => tx.execute(
                    "UPDATE handoffs SET agent='[expired]', session='[expired]'
                     WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4
                       AND outcome IS NOT NULL AND finished < ?5
                       AND (agent!='[expired]' OR session!='[expired]')",
                    params![key.owner,key.bot,key.project,key.task,cutoff(days)],
                )?,
            };
            tx.commit()?;
            Ok((lessons,destinations))
        }).await
    }

    pub async fn is_retired(&self) -> Result<bool, StoreError> {
        self.submit(|store, key| is_retired(&store.0, key)).await
    }
    /// Operator-only. This does not erase backups, remote copies or agent history.
    pub async fn retire_task(&self, expected: i64) -> Result<(), StoreError> {
        self.submit(move |store, key| {
            let tx = store
                .0
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let ready: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM checkpoints
                 WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 AND revision=?5
                   AND json_type(body,'$.unresolved_effects')='array'
                   AND json_array_length(body,'$.unresolved_effects')=0)
                 AND NOT EXISTS(SELECT 1 FROM handoffs
                 WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 AND outcome IS NULL)",
                params![key.owner, key.bot, key.project, key.task, expected],
                |r| r.get(0),
            )?;
            if !ready {
                return Err(StoreError::Conflict);
            }
            tx.execute(
                "INSERT INTO retired_tasks(digest) VALUES (?1)",
                [&fingerprint(key)[..]],
            )?;
            for table in [
                "lesson_versions",
                "lesson_approvals",
                "lesson_proposals",
                "workflow_events",
                "recall_counts",
                "handoffs",
                "checkpoint_events",
                "checkpoints",
            ] {
                tx.execute(
                    &format!(
                        "DELETE FROM {table} WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4"
                    ),
                    [key.owner, key.bot, key.project, key.task],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }
}
