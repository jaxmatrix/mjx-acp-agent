//! Append-only bot revisions. A bot spans tasks, never owners or projects.
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::{BoundTask, StoreError, TaskKey};

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptMode {
    Default,
    Append,
    Override,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillLock {
    pub requested: Vec<String>,
    pub pins: Vec<mjx_skills::Pin>,
}

/// Portable content only. No grants, credentials, or session handles.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BotDefinition {
    pub name: String,
    pub mode: PromptMode,
    pub instructions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<SkillLock>,
}

impl BotDefinition {
    pub(crate) fn valid(&self) -> bool {
        !self.name.trim().is_empty()
            && self.name.len() <= 128
            && self.instructions.len() <= 32768
            && match self.mode {
                PromptMode::Default => self.instructions.is_empty() && self.skills.is_none(),
                PromptMode::Append | PromptMode::Override => !self.instructions.trim().is_empty(),
            }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct BotRevision {
    pub id: String,
    pub revision: i64,
    pub archived: bool,
    pub definition: BotDefinition,
}

pub(crate) const MIGRATION: &str = "CREATE TABLE bot_revisions (
    owner TEXT NOT NULL, project TEXT NOT NULL, bot TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision > 0),
    archived INTEGER NOT NULL CHECK(archived IN (0,1)),
    definition TEXT NOT NULL,
    PRIMARY KEY (owner, project, bot, revision)
) STRICT;
PRAGMA user_version = 3;";

pub(crate) fn read(
    db: &Connection,
    key: TaskKey<'_>,
    revision: Option<i64>,
) -> Result<Option<BotRevision>, StoreError> {
    let row = db
        .query_row(
            "SELECT revision, archived, definition FROM bot_revisions
         WHERE owner=?1 AND project=?2 AND bot=?3 AND (?4 IS NULL OR revision=?4)
         ORDER BY revision DESC LIMIT 1",
            params![key.owner, key.project, key.bot, revision],
            |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, String>(2)?)),
        )
        .optional()?;
    row.map(|(revision, archived, body)| {
        Ok(BotRevision {
            id: key.bot.to_owned(),
            revision,
            archived,
            definition: serde_json::from_str(&body)?,
        })
    })
    .transpose()
}

enum Change {
    Save(BotDefinition),
    Archive(bool),
    Clone(String),
}

impl BoundTask {
    /// None reads the head; a pinned run should request its exact revision.
    pub async fn bot(&self, revision: Option<i64>) -> Result<Option<BotRevision>, StoreError> {
        self.submit(move |store, key| read(&store.0, key, revision))
            .await
    }

    pub async fn save_bot(
        &self,
        expected: i64,
        definition: BotDefinition,
    ) -> Result<BotRevision, StoreError> {
        self.change(expected, Change::Save(definition)).await
    }

    pub async fn archive_bot(
        &self,
        expected: i64,
        archived: bool,
    ) -> Result<BotRevision, StoreError> {
        self.change(expected, Change::Archive(archived)).await
    }

    pub async fn clone_bot(&self, expected: i64, name: String) -> Result<BotRevision, StoreError> {
        self.change(expected, Change::Clone(name)).await
    }

    async fn change(&self, expected: i64, change: Change) -> Result<BotRevision, StoreError> {
        self.submit(move |store, key| {
            let tx = store
                .0
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let previous = read(&tx, key, None)?;
            if previous.as_ref().map_or(0, |r| r.revision) != expected {
                return Err(StoreError::Conflict);
            }
            let mut id = key.bot.to_owned();
            let mut revision = expected.checked_add(1).ok_or(StoreError::Conflict)?;
            let (definition, archived) = match change {
                Change::Save(definition) => {
                    if previous.is_some_and(|r| r.archived) {
                        return Err(StoreError::Conflict);
                    }
                    (definition, false)
                }
                Change::Archive(value) => {
                    let current = previous.ok_or(StoreError::Conflict)?;
                    if current.archived == value {
                        return Err(StoreError::Conflict);
                    }
                    (current.definition, value)
                }
                Change::Clone(name) => {
                    let current = previous.ok_or(StoreError::Conflict)?;
                    id = uuid::Uuid::new_v4().to_string();
                    revision = 1;
                    (
                        BotDefinition {
                            name,
                            ..current.definition
                        },
                        false,
                    )
                }
            };
            if !definition.valid() {
                return Err(StoreError::InvalidBot);
            }
            let body = serde_json::to_string(&definition)?;
            tx.execute(
                "INSERT INTO bot_revisions (owner, project, bot, revision, archived, definition)
                        VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![key.owner, key.project, id, revision, archived, body],
            )?;
            tx.commit()?;
            Ok(BotRevision {
                id,
                revision,
                archived,
                definition,
            })
        })
        .await
    }
}
