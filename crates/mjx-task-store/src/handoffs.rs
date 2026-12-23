//! Dispatch receipts contain identifiers and size, not prompts or transcripts.
use crate::{BoundTask, StoreError};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

pub(crate) const MIGRATION: &str = "CREATE TABLE handoffs (
    seq INTEGER PRIMARY KEY,
    owner TEXT NOT NULL, bot TEXT NOT NULL, project TEXT NOT NULL, task TEXT NOT NULL,
    id TEXT NOT NULL, revision INTEGER NOT NULL, agent TEXT NOT NULL, session TEXT NOT NULL,
    bytes INTEGER NOT NULL, started INTEGER NOT NULL DEFAULT (unixepoch()),
    outcome TEXT, finished INTEGER,
    UNIQUE (owner, bot, project, task, id)
) STRICT;
CREATE UNIQUE INDEX pending_dispatch ON handoffs(owner, bot, project, task) WHERE outcome IS NULL;
CREATE INDEX latest_dispatch ON handoffs(owner, bot, project, task, seq);
PRAGMA user_version = 4;";

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Handoff {
    pub id: String,
    pub revision: i64,
    pub agent: String,
    pub session: String,
    pub bytes: u32,
}

/// EndTurn records the ACP response, never verification of the underlying work.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Uncertain,
    EndTurn,
    Cancelled,
    Refused,
    Limited,
    Failed,
    Reconciled,
}

#[derive(Debug, Serialize)]
pub struct Receipt {
    pub intent: Handoff,
    pub started: i64,
    pub finished: Option<i64>,
    pub outcome: Outcome,
}

impl BoundTask {
    /// A single conditional insert checks the checkpoint and reserves its task.
    /// Never grant permission twice, even if the first response was lost.
    pub async fn begin_handoff(&self, intent: Handoff) -> Result<(), StoreError> {
        if !(1..=16384).contains(&intent.bytes)
            || [&intent.id, &intent.agent, &intent.session]
                .iter()
                .any(|s| s.trim().is_empty() || s.len() > 512)
        {
            return Err(StoreError::InvalidHandoff);
        }
        self.submit(move |store, key| {
            let count = store.0.execute(
                "INSERT INTO handoffs(owner, bot, project, task, id, revision, agent, session, bytes)
                 SELECT owner, bot, project, task, ?5, revision, ?7, ?8, ?9 FROM checkpoints
                 WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 AND revision=?6
                 AND json_type(body, '$.unresolved_effects')='array'
                 AND json_array_length(body, '$.unresolved_effects')=0
                 ON CONFLICT DO NOTHING",
                params![key.owner,key.bot,key.project,key.task,intent.id,intent.revision,intent.agent,intent.session,intent.bytes],
            )?;
            if count != 1 { return Err(StoreError::Conflict); }
            Ok(())
        }).await
    }

    /// On transport loss leave the intent unresolved. Explicit reconciliation or
    /// a known terminal response is required before another handoff.
    pub async fn finish_handoff(&self, id: &str, outcome: Outcome) -> Result<(), StoreError> {
        if outcome == Outcome::Uncertain {
            return Err(StoreError::InvalidHandoff);
        }
        let id = id.to_owned();
        let encoded = serde_json::to_string(&outcome)?;
        self.submit(move |store, key| {
            let count = store.0.execute(
                "UPDATE handoffs SET outcome=?6, finished=coalesce(finished, unixepoch())
                 WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 AND id=?5
                 AND (outcome IS NULL OR outcome=?6)",
                params![key.owner, key.bot, key.project, key.task, id, encoded],
            )?;
            if count != 1 {
                return Err(StoreError::Conflict);
            }
            Ok(())
        })
        .await
    }

    pub async fn last_handoff(&self) -> Result<Option<Receipt>, StoreError> {
        self.submit(|store, key| {
            let row = store
                .0
                .query_row(
                    "SELECT id,revision,agent,session,bytes,started,finished,outcome FROM handoffs
                 WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 ORDER BY seq DESC LIMIT 1",
                    [key.owner, key.bot, key.project, key.task],
                    |r| {
                        Ok((
                            Handoff {
                                id: r.get(0)?,
                                revision: r.get(1)?,
                                agent: r.get(2)?,
                                session: r.get(3)?,
                                bytes: r.get(4)?,
                            },
                            r.get(5)?,
                            r.get(6)?,
                            r.get::<_, Option<String>>(7)?,
                        ))
                    },
                )
                .optional()?;
            row.map(|(intent, started, finished, encoded)| {
                let outcome = match encoded {
                    Some(value) => serde_json::from_str(&value)?,
                    None => Outcome::Uncertain,
                };
                Ok(Receipt {
                    intent,
                    started,
                    finished,
                    outcome,
                })
            })
            .transpose()
        })
        .await
    }
}
