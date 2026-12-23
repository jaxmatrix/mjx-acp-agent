//! Local review only. No changes to active bots, skills or permissions.
mod activation;
pub mod evaluation;
pub mod recurrence;
pub(crate) use activation::ACTIVATION;
pub use activation::LessonRevision;

use crate::{BoundTask, StoreError, TaskKey};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

pub(crate) const MIGRATION: &str = "CREATE TABLE lesson_proposals (
    owner TEXT NOT NULL, bot TEXT NOT NULL, project TEXT NOT NULL, task TEXT NOT NULL,
    id TEXT NOT NULL UNIQUE, revision INTEGER NOT NULL, selection INTEGER NOT NULL,
    digest BLOB NOT NULL, rejected INTEGER NOT NULL DEFAULT 0 CHECK(rejected IN (0,1)),
    PRIMARY KEY(owner,bot,project,task,digest)
) STRICT;
PRAGMA user_version=9;";
use serde::Serialize;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LearningMode {
    #[default]
    Off,
    Observe,
    Suggest,
}

#[derive(Serialize)]
pub struct Review {
    revision: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    draft: Option<Draft>,
}

#[derive(Serialize)]
struct Draft {
    constraint: usize,
    addition: String,
    status: &'static str,
}

impl BoundTask {
    /// Keep the source reference and fingerprint only. Replaying the same
    /// selection returns the original id; a newer source invalidates that id.
    pub async fn retain_proposal(
        &self,
        mode: LearningMode,
        expected: i64,
        selected: usize,
    ) -> Result<String, StoreError> {
        if mode != LearningMode::Suggest {
            return Err(StoreError::Conflict);
        }
        self.submit(move |store, key| {
            let tx = store.0.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let draft = review(&tx, key, expected, Some(selected))?.draft.ok_or(StoreError::Conflict)?;
            let digest = Sha256::digest(draft.addition.as_bytes());
            let id: String = tx.query_row(
                "INSERT INTO lesson_proposals(owner,bot,project,task,id,revision,selection,digest)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(owner,bot,project,task,digest) DO UPDATE SET
                   id=CASE WHEN revision=excluded.revision AND selection=excluded.selection
                           THEN id ELSE excluded.id END,
                   revision=excluded.revision, selection=excluded.selection
                 WHERE rejected=0 RETURNING id",
                params![key.owner,key.bot,key.project,key.task,uuid::Uuid::new_v4().to_string(),expected,selected as i64,&digest[..]],
                |row| row.get(0),
            ).optional()?.ok_or(StoreError::Conflict)?;
            tx.commit()?;
            Ok(id)
        }).await
    }

    pub async fn reject_proposal(&self, mode: LearningMode, id: &str) -> Result<(), StoreError> {
        if mode != LearningMode::Suggest {
            return Err(StoreError::Conflict);
        }
        let id = id.to_owned();
        self.submit(move |store,key| {
            let changed = store.0.execute(
                "UPDATE lesson_proposals SET rejected=1 WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 AND id=?5",
                params![key.owner,key.bot,key.project,key.task,id],
            )?;
            if changed != 1 { return Err(StoreError::Conflict); }
            Ok(())
        }).await
    }

    /// Mode comes from local policy. A correction marks the whole checkpoint,
    /// so never guess which constraint changed or reuse a superseded body.
    pub async fn review_correction(
        &self,
        mode: LearningMode,
        expected: i64,
        selected: Option<usize>,
    ) -> Result<Option<Review>, StoreError> {
        if mode == LearningMode::Off {
            return Ok(None);
        }
        let selection = selected.filter(|_| mode == LearningMode::Suggest);
        self.submit(move |store, key| {
            let tx = store.0.transaction()?;
            let result = review(&tx, key, expected, selection)?;
            tx.commit()?;
            Ok(Some(result))
        })
        .await
    }
}

fn review(
    db: &Connection,
    key: TaskKey<'_>,
    expected: i64,
    selection: Option<usize>,
) -> Result<Review, StoreError> {
    if selection.is_some_and(|i| i > i32::MAX as usize) {
        return Err(StoreError::Conflict);
    }
    let path = selection.map(|i| format!("$.constraints[{i}]"));
    // One snapshot; observation projects no checkpoint text.
    let text: Option<String> = db
        .query_row(
            "SELECT CASE WHEN ?6 IS NOT NULL THEN json_extract(c.body, ?6) END
                 FROM checkpoints c JOIN checkpoint_events e
                 USING(owner, bot, project, task, revision)
                 WHERE c.owner=?1 AND c.bot=?2 AND c.project=?3 AND c.task=?4
                   AND c.revision=?5 AND e.correction=1",
            params![key.owner, key.bot, key.project, key.task, expected, path],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(StoreError::Conflict)?;
    let draft = match selection {
        None => None,
        Some(constraint) => {
            let addition = text
                .filter(|s| !s.trim().is_empty() && s.len() <= 4096)
                .ok_or(StoreError::Conflict)?;
            let digest = Sha256::digest(addition.as_bytes());
            let rejected: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM lesson_proposals WHERE owner=?1 AND bot=?2
                         AND project=?3 AND task=?4 AND digest=?5 AND rejected=1)",
                params![key.owner, key.bot, key.project, key.task, &digest[..]],
                |row| row.get(0),
            )?;
            if rejected {
                return Err(StoreError::Conflict);
            }
            Some(Draft {
                constraint,
                addition,
                status: "pending",
            })
        }
    };
    Ok(Review {
        revision: expected,
        draft,
    })
}
